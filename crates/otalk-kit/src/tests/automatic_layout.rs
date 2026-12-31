//! Measure the native controls after the worker and the window have both
//! handled a resize. The desktop tests also turn on Night Light, which
//! app_server applies after the kit paints the dark palette.

#[path = "automatic_layout/breakdown.rs"]
mod breakdown;
#[path = "automatic_layout/color_plane.rs"]
mod color_plane;
#[path = "automatic_layout/date_picker.rs"]
mod date_picker;
#[path = "automatic_layout/form_stops.rs"]
mod form_stops;
#[path = "automatic_layout/item_list.rs"]
mod item_list;
#[path = "automatic_layout/list_navigation.rs"]
mod list_navigation;
#[path = "automatic_layout/models.rs"]
mod models;
#[path = "automatic_layout/toggle_matrix.rs"]
mod toggle_matrix;
#[path = "automatic_layout/toolbar.rs"]
mod toolbar;

use super::*;
use olo_kit::{
    commands::UiNode,
    metrics as m,
    palette::ThemeMode,
    review, style, theme,
    widgets::{DEFAULT_RING, SCROLL_BAR},
};
use otalk_lang::{library::library, types::Type};
use std::collections::BTreeSet;

const SCALES: [f32; 5] = [1., 1.25, 1.5, 1.75, 2.];
const ROOMS: [(u32, u32); 8] = [(840, 560), (320, 432), (320, 320), (360, 432), (360, 320), (480, 432), (720, 480), (1280, 800)];
type Native = WindowHandle<Window>;

struct RestoreLook(ThemeMode);
impl Drop for RestoreLook {
    fn drop(&mut self) {
        theme::set_standalone_mode(self.0);
    }
}

fn room(window: &Native, width: u32, height: u32, scale: f32) -> Vec<UiNode> {
    let requested = olo_kit::size(px(width as f32), px(height as f32));
    lint::drawn(window, move |cx| {
        cx.set_headless_scale(scale);
        cx.resize_window(requested);
    });
    lint::until_drawn(window, "the new viewport and scale", move |w, cx| {
        let size = cx.viewport_size();
        // The window gets its new size before the worker chooses the
        // panes for it. An empty queue can still belong to the old size.
        !cx.resize_pending()
            && (f32::from(size.width) - width as f32).abs() <= 0.5
            && (f32::from(size.height) - height as f32).abs() <= 0.5
            && cx.scale_factor() == scale
            && w.running.is_none()
            && w.queue.is_empty()
            && (w.error.is_some() || w.picture.as_ref().is_some_and(|p| p.viewport == viewport(cx, w.options.foundation)))
    });
    wait(window);
    let nodes = lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(!nodes.is_empty(), "{width}×{height} at {scale}×");
    nodes
}

fn named<'a>(nodes: &'a [UiNode], name: &str) -> &'a UiNode {
    let mut matches = nodes.iter().filter(|n| !n.offscreen && n.name.as_deref() == Some(name));
    let node = matches.next().unwrap_or_else(|| panic!("Missing {name:?} in {nodes:#?}"));
    assert!(matches.next().is_none(), "More than one visible {name} in {nodes:#?}");
    assert!(node.width > 0. && node.height > 0., "{node:?}");
    node
}

fn near(a: f32, b: f32, what: &str) {
    assert!((a - b).abs() <= 1., "{what} differed by more than one point, {a} and {b}");
}

fn right(n: &UiNode) -> f32 {
    n.x + n.width
}

fn bottom(n: &UiNode) -> f32 {
    n.y + n.height
}

// ScrollView draws two lines on each edge, snapped to device pixels.
fn scroll_frame(scale: f32) -> f32 {
    2. * style::line_pixels(scale) / scale
}

fn row_inset(x: f32, edge: f32, scale: f32) {
    let pixels = (x - edge) * scale;
    let expected = (m::TIGHT / 2. + m::SELECTION_PAD) * scale;
    assert!((expected.floor() - 0.02..=expected.ceil() + 0.02).contains(&pixels), "{pixels} pixels from the row edge at {scale}×");
}

fn inside(n: &UiNode, width: u32, height: u32) {
    assert!(n.x >= -0.5 && n.y >= -0.5 && right(n) <= width as f32 + 0.5 && bottom(n) <= height as f32 + 0.5, "{n:?} outside {width}×{height}");
}

fn separate(first: &UiNode, second: &UiNode) {
    assert!(right(first) <= second.x + 0.5 || right(second) <= first.x + 0.5 || bottom(first) <= second.y + 0.5 || bottom(second) <= first.y + 0.5, "These controls overlap: {first:?} and {second:?}");
}

fn inspect(nodes: &[UiNode], names: &[&str], width: u32, height: u32) {
    for (i, name) in names.iter().enumerate() {
        let current = named(nodes, name);
        inside(current, width, height);
        for other in &names[..i] {
            separate(current, named(nodes, other));
        }
    }
}

fn baseline(lines: &[(String, f32, f32)], name: &str) -> f32 {
    lines.iter().find(|(label, _, _)| label == name).unwrap_or_else(|| panic!("Missing painted text {name:?} in {lines:?}")).1
}

fn input_state(window: &Native, key: &'static str) -> serde_json::Value {
    on(window, move |w, cx| json!(w.controls.inputs.save(cx))[key].clone())
}

fn click_button(w: &Native, name: &str) {
    let at = center(w, name);
    click_at(w, at, olo_kit::MouseButton::Left, true);
    click_at(w, at, olo_kit::MouseButton::Left, false);
    wait(w);
}

fn absent(nodes: &[UiNode], names: &[&str]) {
    for name in names {
        assert!(!nodes.iter().any(|n| n.name.as_deref() == Some(name)), "{name:?} is still in the native tree: {nodes:#?}");
    }
}

fn encloses(group: &UiNode, child: &UiNode) {
    assert!(group.x <= child.x + 1. && group.y <= child.y + 1. && right(group) + 1. >= right(child) && bottom(group) + 1. >= bottom(child), "{child:?} outside {group:?}");
}

#[test]
fn decorative_columns_hide_native_controls_without_changing_their_input() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Mixer {
            state decorative = false
            state draft = "Morning"
            state visible = "Main"
            state level = 0.5
            state count = 0
            view {
                Column(grow: 1, gap: 8, pad: 12) {
                    Column(gap: 8, hidden: decorative) {
                        Text("Rehearsal in the north studio", width: 100)
                        Field(draft, id: "note", name: "Studio note", change: s => draft = s)
                        Slider(level, name: "Volume", from: 0.0, to: 1.0, change: n => level = n)
                        Button("Add marker", press: () => count += 1)
                    }
                    Field(visible, id: "track", name: "Track", change: s => visible = s)
                    Text("{count}", name: "Markers")
                }
                Commands("View") { Button("Toggle details", id: "toggle", press: () => decorative = !decorative) }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    let details = ["Studio note", "Volume", "Add marker", "Rehearsal in the north studio"];
    let initial = room(w, 540, 410, 1.5);
    for name in details {
        assert!(initial.iter().any(|n| n.name.as_deref() == Some(name)), "{name}");
    }
    let marker = center(w, "Add marker");
    press(w, "otalk:toggle");
    wait(w);
    let nodes = lint::nodes(w);
    absent(&nodes, &details);
    assert!(!nodes.iter().any(|n| n.value.as_deref() == Some("Morning")));
    lint::drawn(w, |cx| {
        assert!(cx.cut_texts().iter().any(|(_, text)| text.as_ref() == "Rehearsal in the north studio"));
        let controls = cx.agent_nodes();
        assert_eq!(controls.len(), cx.agent_lineages().len());
        let track = controls.iter().position(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == "Track")).unwrap();
        assert!(cx.focus_agent_node(track));
    });
    assert!(named(&lint::nodes(w), "Track").focused);
    click_at(w, marker, olo_kit::MouseButton::Left, true);
    click_at(w, marker, olo_kit::MouseButton::Left, false);
    wait(w);
    assert_eq!(read(w, "Markers"), "1");
    press(w, "otalk:toggle");
    wait(w);
    assert_eq!(read(w, "Studio note"), "Morning");
    assert_eq!(center(w, "Add marker"), marker);
    w.close();
}

const FORM: &str = r#"app Shipping {
    state client = "Marina"
    state address = "Dock 7"
    state show = true
    state saved = 0
    view {
        Panel(density: .regular) {
            Section(title: "Shipping details", density: .compact) {
                Form(labels: .auto, density: .regular) {
                    Labeled("Client") {
                        Field(client, id: "client", name: "Client input", focus: true, hint: "Client name",
                            change: t => client = t, enter: () => saved += 1)
                    }
                    Labeled("Delivery address", away: !show) {
                        Field(address, id: "address", name: "Address input", change: t => address = t)
                    }
                }
            }
            ActionBar(position: .end, density: .regular) {
                Button("Show address", id: "toggle", kind: .plain, press: () => show = !show)
                Button("Save draft", id: "save", kind: .main, press: () => saved += 1)
            }
        }
    }
}"#;

#[test]
fn the_whole_form_reflows_together_at_every_display_scale() {
    let _lint = Lint::new();
    let _restore = RestoreLook(theme::palette().mode);
    let hub = sample(FORM);
    let w = &hub.windows[&1];
    for scale in SCALES {
        let mut previous = Vec::new();
        for look in [ThemeMode::Light, ThemeMode::Dark] {
            theme::set_standalone_mode(look);
            for (i, (width, height)) in ROOMS.into_iter().enumerate() {
                let nodes = room(w, width, height, scale);
                let names = ["Client", "Delivery address", "Client input", "Address input", "Show address", "Save draft"];
                inspect(&nodes, &names, width, height);
                let (first, second) = (named(&nodes, "Client input"), named(&nodes, "Address input"));
                let (a, b) = (named(&nodes, "Client"), named(&nodes, "Delivery address"));
                assert!(first.y < second.y && first.height >= 20. && second.height >= 20., "{nodes:#?}");
                near(first.x, second.x, "field starts");
                near(right(first), right(second), "field ends");
                // A short tile can fit both rows by keeping the labels
                // beside the fields and using a narrower text well.
                if width <= 360 && height == 432 {
                    assert!(bottom(a) <= first.y + 1. && bottom(b) <= second.y + 1., "{width}×{height} at {scale}×: {nodes:#?}");
                    // TextInput reports the editable area inside TextControl.
                    near(a.x, first.x - m::TEXT_INSET, "stacked client label");
                    near(b.x, second.x - m::TEXT_INSET, "stacked address label");
                } else {
                    assert!(right(a) <= first.x - m::TEXT_INSET && right(b) <= second.x - m::TEXT_INSET, "{width}×{height} at {scale}×: {nodes:#?}");
                    let minimum = if height == 320 { 1.5 } else { 3. } * m::BUTTON_MIN_WIDTH;
                    assert!(first.width + 2. * m::TEXT_INSET >= minimum - 1., "{first:?}");
                    near(a.y + a.height * 0.5, first.y + first.height * 0.5, "client label centre");
                    near(b.y + b.height * 0.5, second.y + second.height * 0.5, "address label centre");
                }
                let (toggle, save) = (named(&nodes, "Show address"), named(&nodes, "Save draft"));
                assert!(bottom(second) <= save.y && save.clickable && save.enabled && save.height >= 22.);
                near(toggle.y, save.y, "action tops");
                near(bottom(toggle), bottom(save), "action bottoms");
                let painted = lint::drawn(w, review::drawn_lines);
                near(baseline(&painted, "Show address"), baseline(&painted, "Save draft"), "painted action baselines");
                let positions = names.map(|name| {
                    let n = named(&nodes, name);
                    [n.x, n.y, n.width, n.height]
                });
                if look == ThemeMode::Light {
                    previous.push(positions);
                } else {
                    for (dark, light) in positions.into_iter().zip(previous[i]) {
                        for (a, b) in dark.into_iter().zip(light) {
                            near(a, b, "geometry after a palette change");
                        }
                    }
                }
            }
        }
    }
    w.close();
}

#[test]
fn an_alert_above_fixed_rows_scrolls_only_when_the_actions_would_be_cut_off() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Travel {
            state minutes = 0
            state saves = 0
            on key(k) { if k.name == "Enter" { minutes = 60 / minutes } }
            view { Panel {
                Text("Saves  {saves}", name: "Saves")
                Text("Minutes  {minutes}", name: "Minutes")
                ActionBar {
                    Button("Set Duration", press: () => minutes = 15)
                    Button("Clear", press: () => minutes = 0)
                    Button("Save", kind: .main, press: () => saves += 1)
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    for height in [334, 220] {
        room(w, 400, height, 1.);
        on(w, |_, cx| cx.headless_key("enter")).recv_timeout(lint::DRAWN_GUARD).unwrap();
        lint::until_drawn(w, "the failed time calculation", |w, _| w.error.is_some() && w.running.is_none() && w.queue.is_empty());
        let tree = || lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
        let top = tree();
        inspect(&top, &["Dismiss", "Retry"], 400, height);
        assert_eq!(top.iter().any(|n| n.role == "ScrollBar" && !n.offscreen), height == 220, "{top:#?}");
        if height == 220 {
            let at = olo_kit::point(px(8.), px(80.));
            on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(400.)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
        }
        inspect(&tree(), &["Saves", "Minutes", "Set Duration", "Clear", "Save"], 400, height);
        click_button(w, "Clear");
    }
    w.close();
}

#[test]
fn a_failed_action_in_a_short_window_keeps_the_draft_and_its_controls_separate() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Entries {
            state project = ""
            state start = "09:00"
            state end = "10:00"
            state note = "Meeting"
            state units = 0
            state saves = 0
            view { Panel { Form {
                Labeled("Project") { Field(project, id:"project", name:"Project field", focus:true, change:t=>project=t) }
                FieldRow {
                    Labeled("Start") { Field(start, name:"Start field", change:t=>start=t) }
                    Labeled("End") { Field(end, name:"End field", change:t=>end=t) }
                }
                Editor(note, name:"Note", change:t=>note=t)
                ActionBar {
                    Button("Check", id:"validate", press:()=>units=60/units)
                    Button("Save Entry", kind:.main, press:()=>saves+=1)
                }
            } } }
        }"#,
    );
    let w = &hub.windows[&1];
    room(w, 360, 240, 1.);
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Garden".into())));
    wait(w);
    press(w, "select-all");
    let selection = input_state(w, "project");
    assert_eq!(selection["focused"], true);
    let fields = ["Project field", "Start field", "End field", "Note", "Check", "Save Entry"];
    for (height, action) in [(240, "Dismiss"), (240, "Retry"), (560, "Dismiss")] {
        room(w, 360, height, 1.);
        press(w, "otalk:validate");
        lint::until_drawn(w, "the failed check", |w, _| w.error.is_some());
        let tree = || lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
        inspect(&tree(), &["Dismiss", "Retry", "Project field", "Start field"], 360, height);
        let scroll = |dy| {
            let at = olo_kit::point(px(8.), px(80.));
            on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(dy)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
        };
        if height == 240 {
            scroll(500.);
        }
        inspect(&tree(), &fields, 360, height);
        if action == "Retry" {
            // Correcting the entry hides the scroller. A second failure
            // must start at the message, even after editing at the bottom.
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Compost".into())));
            wait(w);
            assert_eq!(read(w, "Project field"), "Compost");
            press(w, "otalk:validate");
            lint::until_drawn(w, "the next failed check", |w, _| w.error.is_some());
        } else if height == 240 {
            // Trying the same action again must reveal even an identical error.
            press(w, "otalk:validate");
            lint::until_drawn(w, "the repeated check", |w, _| w.running.is_none() && w.queue.is_empty());
        }
        inspect(&tree(), &["Dismiss", "Retry"], 360, height);
        click_button(w, action);
        inspect(&tree(), &fields, 360, height);
        if action == "Retry" {
            assert_eq!(read(w, "Project field"), "Compost");
            press(w, "select-all");
            on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Garden".into())));
            wait(w);
            press(w, "select-all");
        }
        assert_eq!(input_state(w, "project"), selection);
        assert_eq!(read(w, "Project field"), "Garden");
        assert_eq!(on(w, |w, _| w.picture.as_ref().unwrap().state["saves"].clone()), 0);
    }
    w.close();
}

#[test]
fn form_reflow_keeps_selection_composition_and_undo_and_removes_hidden_pairs() {
    let _lint = Lint::new();
    let hub = sample(FORM);
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    press(w, "select-all");
    let selected = input_state(w, "client");
    assert_eq!(selected["focused"], true);
    assert_eq!(selected["selection"], json!({"start":0,"end":6}));
    for (width, height, scale) in [(360, 432, 1.25), (360, 320, 1.5), (840, 560, 2.)] {
        room(w, width, height, scale);
        assert_eq!(input_state(w, "client"), selected);
    }
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Mark("あ".into())));
    assert!(on(w, |w, cx| w.controls.inputs.composing(cx)));
    room(w, 360, 432, 1.75);
    assert!(on(w, |w, cx| w.controls.inputs.composing(cx)));
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("青".into())));
    lint::until_drawn(w, "the committed client name", |w, _| w.picture.as_ref().is_some_and(|p| p.state["client"] == "青"));
    room(w, 840, 560, 1.5);
    press(w, "undo");
    wait(w);
    assert_eq!(read(w, "Client input"), "Marina");
    press(w, "otalk:toggle");
    wait(w);
    let nodes = lint::nodes(w);
    assert!(!nodes.iter().any(|n| matches!(n.name.as_deref(), Some("Delivery address" | "Address input"))));
    assert!(input_state(w, "address").is_object());
    press(w, "otalk:toggle");
    wait(w);
    assert_eq!(read(w, "Address input"), "Dock 7");
    w.close();
}

// Keep the same checked source as a window crosses each layout boundary.
#[test]
fn review_waits_for_the_worker_to_choose_the_panes_for_this_width() {
    let _lint = Lint::new();
    let build = || {
        let source = r#"app Orders {
            view { Panel { Text(if window.narrow { "List" } else { "List and detail" }, name: "Mode") } }
        }"#;
        let program = compile(Inputs { app: source, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    };
    let dir = tempfile::tempdir().unwrap();
    let desktop = Desktop::new("olo.otalk-resize", "Orders", build).size(840., 560.).revisions(dir.path().join("active"), build);
    let mut host = Participant::pause(desktop, 1);
    let w = host.hub.windows[&1].clone();
    let pending = || lint::drawn(&w, |cx| cx.window_state::<review::LayoutPending>().0);
    assert_eq!(read(&w, "Mode"), "List and detail");
    assert!(!pending());
    lint::drawn(&w, |cx| cx.resize_window(olo_kit::size(px(330.), px(207.))));
    lint::until_drawn(&w, "narrow window with the preceding view", |w, cx| !cx.resize_pending() && w.viewport.0 == 330.);
    assert!(pending());
    host.stage().unwrap();
    host.release(Ok(()));
    wait(&w);
    assert_eq!(read(&w, "Mode"), "List");
    assert!(!pending());
    w.close();
}

#[test]
fn tool_segments_fold_before_the_width_menu_leaves_its_caption() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Tools {
        state tool = 0
        state width = 0
        view { Panel(density: .compact) {
            Toolbar {
                Choices(["Pinsel", "Pixel", "Linie", "Rechteck", "Radierer", "Füllen", "Pipette", "Auswahl"],
                    tool, name: "Werkzeug", presentation: .segments, change: i => tool = i)
                Text("Breite", align: .end)
                Choices(["1 px", "49 px"], width, name: "Strichstärke", presentation: .menu, change: i => width = i)
            }
        } }
    }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [720, 976] {
            let nodes = room(w, width, 560, scale);
            let field = named(&nodes, "Strichstärke");
            let tool = named(&nodes, if width == 720 { "Werkzeug" } else { "Pinsel" });
            near(field.y, tool.y, "tool and stroke width");
            let caption = named(&nodes, "Breite");
            assert!(caption.y >= field.y && caption.y < field.y + field.height);
        }
    }
    w.close();
}

#[test]
fn wrapped_toolbars_give_choices_the_width_of_the_longest_option() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Log {
        state page = 0
        view { Panel {
            Toolbar {
                Button("Exkursionen", press:()=>page=0)
                Text("Cedar Landing", style:.heading)
                Text("29. Feb. 2028")
                Text("2 Vögel")
                Choices(["Sichtungen","Summen"], page, name:"Ansicht", change:i=>page=i)
                Button("Fortsetzen", press:()=>page=0)
                Button("Neue Sichtung", short:"Neu", press:()=>page=0)
            }
            ItemList(name:"Log") { ListItem { Text("Marsh wren") } }
        } }
    }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let nodes = room(w, 330, 207, scale);
        let choice = named(&nodes, "Ansicht");
        let needed = olo_kit::widgets::MenuField::new("choices", vec!["Sichtungen".into(), "Summen".into()], 0).natural_width();
        assert!(choice.width >= needed, "The menu needs {needed} points, got {} at {scale}×", choice.width);
        near(choice.y, named(&nodes, "Neue Sichtung").y, "last action and folded choices");
        inside(named(&nodes, "Marsh wren"), 330, 207);
    }
    w.close();
}

const PORTIONS: &str = r#"app Portions {
    state count = 9
    state saved = 0
    view {
        Panel {
            Form {
                Labeled("Guests") {
                    Stepper(count, id: "portions", name: "Portions", from: -10, to: 999,
                        step: 2, change: n => count = n, focus: true, enter: () => saved = count)
                }
            }
            ListItem { Text("Soup", style: .heading); Text("Quantity", style: .heading) }
            ItemList(name: "Order") {
                ListItem {
                    Check(true, label: "Butternut squash and red lentil soup", change: b => saved = 1)
                    Stepper(count, name: "Bowls", from: -10, to: 999, edit: n => { if let value = n { count = value } })
                }
            }
        }
    }
}"#;

#[test]
fn labeled_steppers_keep_their_units_near_the_buttons() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Delivery {
            state count = 3
            state unit = 1
            view {
                Panel(density: .compact) {
                    Form(density: .compact, labels: .beside) {
                        Labeled("Every") {
                            Stepper(count, from: 1, to: 120, name: "Interval", change: n => count = n)
                            Choices(["Weeks", "Months"], unit, name: "Unit", presentation: .menu, change: i => unit = i)
                        }
                        Labeled("Weight") {
                            Stepper(count, from: 1, to: 120, name: "Mass", change: n => count = n)
                            Text("grams")
                            Help("Include the box.")
                        }
                        Labeled("Order") {
                            Stepper(count, from: 1, to: 120, name: "Quantity", width: 136, change: n => count = n)
                            Text("boxes")
                        }
                        Labeled("Delay") {
                            Stepper(count, from: 1, to: 120, name: "Wait", change: n => count = n)
                            Choices(["Weeks", "Complete calendar months"], unit, name: "Duration", presentation: .menu, change: i => unit = i)
                        }
                    }
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for (width, height) in [(840, 560), (330, 320)] {
            let nodes = room(w, width, height, scale);
            let plus = named(&nodes, "Increase Interval");
            let unit = named(&nodes, "Unit");
            let gap = unit.x - right(plus);
            near(gap, m::TIGHT, "menu gap");
            // The input reports its typing area. Compare the painted gaps.
            let inset = (m::TEXT_INSET * scale).round() / scale;
            let inner = plus.x - right(named(&nodes, "Interval")) - inset;
            assert!((gap - inner).abs() * scale <= 1.01, "Stepper gaps {inner} and {gap} at {scale}×");
            near(unit.y + unit.height / 2., plus.y + plus.height / 2., "menu center");
            near(named(&nodes, "grams").x - right(named(&nodes, "Increase Mass")), m::TIGHT, "text gap");
            near(named(&nodes, "boxes").x - named(&nodes, "Decrease Quantity").x, 136. + m::STACK, "explicit width");
            let start = named(&nodes, "Decrease Interval").x;
            for name in ["Decrease Mass", "Decrease Quantity", "Decrease Wait"] {
                near(named(&nodes, name).x, start, "form column");
            }
            let wait = named(&nodes, "Increase Wait");
            let duration = named(&nodes, "Duration");
            inside(duration, width, height);
            if width == 330 {
                near(duration.y - bottom(wait), m::STACK, "wrapped row gap");
                near(duration.x, start, "wrapped menu");
            } else {
                near(duration.x - right(wait), m::TIGHT, "long menu gap");
            }
        }
    }
    w.close();
}

#[test]
fn compact_toolbars_keep_even_spacing_through_a_stepper() {
    let _lint = Lint::new();
    let source = r#"app Rotations {
        state part = 0
        state value = 25
        view {
            Panel {
                Toolbar(density: .compact) {
                    Choices(["Angle", "Scale"], part, presentation: .menu, name: "Transform", change: i => part = i)
                    Stepper(value, from: 0, to: 359, name: "Degrees", change: n => value = n)
                    Button("Reset", press: () => value = 25)
                }
            }
        }
    }"#;
    let hub = open_source(source);
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [720, 412] {
            let nodes = room(w, width, 480, scale);
            let row = ["Transform", "Decrease Degrees", "Degrees", "Increase Degrees", "Reset"];
            inspect(&nodes, &row, width, 480);
            // TextInput reports its editable area. The visible frame extends
            // by the snapped text inset on either side.
            let inset = |n: &UiNode| if n.role == "TextInput" { (m::TEXT_INSET * scale).round() / scale } else { 0. };
            for pair in row.windows(2) {
                let a = named(&nodes, pair[0]);
                let b = named(&nodes, pair[1]);
                let gap = b.x - inset(b) - right(a) - inset(a);
                near(gap, m::TIGHT, &format!("{} to {} gap at {width} and {scale}×", pair[0], pair[1]));
                near(a.y + a.height / 2., b.y + b.height / 2., "stepper center");
            }
        }
    }
    w.close();
}

#[test]
fn steppers_keep_the_whole_field_and_both_buttons_on_one_line() {
    let _lint = Lint::new();
    let _restore = RestoreLook(theme::palette().mode);
    let hub = open_source(PORTIONS);
    let w = &hub.windows[&1];
    for look in [ThemeMode::Light, ThemeMode::Dark] {
        theme::set_standalone_mode(look);
        for scale in SCALES {
            for (width, height) in [(330, 207), (480, 320), (840, 560)] {
                let nodes = room(w, width, height, scale);
                for name in ["Portions", "Bowls"] {
                    let (less, more) = (format!("Decrease {name}"), format!("Increase {name}"));
                    inspect(&nodes, &[&less, name, &more], width, height);
                    let (a, field, b) = (named(&nodes, &less), named(&nodes, name), named(&nodes, &more));
                    let over = style::text_width("1000", style::PLAIN_SIZE, style::mono_font(olo_kit::FontWeight::NORMAL));
                    assert!(field.width >= f32::from(over), "A count one past the limit is clipped at {scale}×");
                    for button in [a, b] {
                        near(button.width, m::CONTROL_HEIGHT, "square step button");
                        near(button.y + button.height / 2., field.y + field.height / 2., "step button center");
                    }
                    // The native input reports the typing area inside the well.
                    let inset = (m::TEXT_INSET * scale).round() / scale;
                    near(field.x - right(a) - inset, m::TIGHT, "left step gap");
                    near(b.x - right(field) - inset, m::TIGHT, "right step gap");
                }
                near(named(&nodes, "Portions").width, named(&nodes, "Bowls").width, "field width");
                let soup = named(&nodes, "Butternut squash and red lentil soup");
                let less = named(&nodes, "Decrease Bowls");
                separate(soup, less);
                near(less.x - right(soup), m::TIGHT, "stepper group gap");
                near(right(named(&nodes, "Quantity")), right(named(&nodes, "Increase Bowls")), "value heading");
            }
        }
    }
    w.close();
}

const BAR: &str = r#"app Dispatch {
    state clicks = 0
    view {
        Panel(density: .compact) {
            Toolbar(density: .compact) {
                Button("Previous week", id: "previous", press: () => clicks += 1)
                Button("Next week", id: "next", press: () => clicks += 1)
                Text("36 hours", name: "Total", emphasis: true)
            }
            ActionBar(position: .end, density: .compact) {
                Button("Archive selection", id: "archive", press: () => clicks += 1)
                Button("Edit shipping address", id: "edit-address", press: () => clicks += 1)
                Button("Save shipment", id: "save-shipment", kind: .main, press: () => clicks += 1)
            }
            Text("{clicks}", name: "Saves", style: .caption)
        }
    }
}"#;

#[test]
fn a_wrapped_bar_keeps_every_label_and_the_primary_button_clickable() {
    let _lint = Lint::new();
    let hub = sample(BAR);
    let w = &hub.windows[&1];
    let names = ["Archive selection", "Edit shipping address", "Save shipment"];
    let mut clicks = 0;
    for scale in SCALES {
        for (width, height) in [(840, 560), (320, 240), (480, 330), (720, 480)] {
            let nodes = room(w, width, height, scale);
            inspect(&nodes, &["Previous week", "Next week", "Total", names[0], names[1], names[2], "Saves"], width, height);
            let actions = names.map(|name| named(&nodes, name));
            let lines = lint::drawn(w, review::drawn_lines);
            for (name, action) in names.into_iter().zip(actions) {
                let natural = olo_kit::widgets::button_width(name, false);
                assert!(action.enabled && action.clickable && action.height >= 22. && action.width >= natural - 1., "{action:?}, natural width {natural}");
                let y = baseline(&lines, name);
                assert!(y > action.y && y < bottom(action), "{name} at {y} outside {action:?}");
            }
            if width == 320 {
                assert!(actions[0].y < actions[2].y, "The buttons did not wrap: {actions:?}");
            } else if width >= 720 {
                near(actions[0].y, actions[2].y, "wide action bar");
            }
            click_button(w, "Save shipment");
            clicks += 1;
            assert_eq!(read(w, "Saves"), clicks.to_string());
        }
    }
    w.close();
}

const RESERVATION: &str = r#"app Reservation {
    state date = "Friday"
    state berth = "12"
    state page = 0
    view {
        Panel {
            Toolbar(name: "Calendar tools") {
                Button("Previous appointment", short: "Earlier", press: () => page -= 1)
                Button("Next appointment", short: "Later", press: () => page += 1)
                Button("Show this week", short: "Week", press: () => page = 0)
            }
            Section(name: "Reservation details") {
                Form {
                    Labeled("Date", name: "Date group") {
                        Field(date, name: "Date input", change: t => date = t)
                        Help("Use the local date.", name: "Date help")
                    }
                    Labeled("Berth", name: "Berth group") {
                        Field(berth, name: "Berth input", change: t => berth = t)
                        Problem("Berth 12 is occupied.", away: berth != "12")
                    }
                }
            }
            Section(name: "Availability") {
                Text("Open berths", name: "Available")
                Text("Page {page}", name: "Current page")
            }
            ActionBar(name: "Reservation actions") {
                Button("Delete", kind: .destructive, press: () => berth = "")
                Button("Cancel", press: () => berth = "12")
                Button("Save", kind: .main, press: () => berth = "7")
            }
        }
    }
}"#;

#[test]
fn notes_follow_their_inputs_and_keep_the_form_and_action_gaps() {
    let _lint = Lint::new();
    let hub = sample(RESERVATION);
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [840, 320, 480] {
            let nodes = room(w, width, 560, scale);
            let group = |name| part(&nodes, "Group", name);
            let calendar = group("Calendar tools");
            let form = group("Reservation details");
            let more = group("Availability");
            let actions = group("Reservation actions");
            near(calendar.y, m::MENU_BAR_HEIGHT + m::WINDOW_INSET, "top inset below the menu");
            near(form.x, m::WINDOW_INSET, "left inset");
            near(width as f32 - right(form), m::WINDOW_INSET, "right inset");
            near(form.y - bottom(calendar), m::SPACING, "space below the toolbar");
            near(more.y - bottom(form), m::SECTION, "section spacing");
            near(named(&nodes, "Current page").y - bottom(named(&nodes, "Available")), m::SPACING, "control spacing");
            near(actions.y - bottom(more), m::WINDOW_INSET, "space above actions");
            near(group("Berth group").y - bottom(group("Date group")), m::STACK, "form spacing");
            inspect(&nodes, &["Date", "Date input", "Date help", "Berth", "Berth input", "Berth 12 is occupied.", "Available", "Delete", "Cancel", "Save"], width, 560);
            let help = part(&nodes, "Label", "Date help");
            let problem = part(&nodes, "Error", "Berth 12 is occupied.");
            let ink = lint::drawn(w, review::drawn_text);
            let line = |name: &str| ink.iter().find(|t| t.label == name).unwrap_or_else(|| panic!("Missing {name:?} in {ink:?}"));
            for (label, row, input, note) in [("Date", "Date group", "Date input", help), ("Berth", "Berth group", "Berth input", problem)] {
                let field = named(&nodes, input);
                let frame = field.x - m::TEXT_INSET;
                encloses(group(row), field);
                encloses(group(row), note);
                near(note.x, frame, "note and field left edges");
                near(note.y - bottom(field), m::TIGHT, "space before a field note");
                if width == 320 {
                    let label_height = (style::PLAIN_SIZE * style::LINE_HEIGHT).ceil();
                    near(field.y - group(row).y - label_height, m::TIGHT, "space below a stacked label");
                    near(line(label).left, frame, "painted label and field frame");
                } else {
                    assert!(line(label).rect.right() < frame);
                    near(line(label).middle, field.y + field.height / 2., "label beside the input");
                }
            }
            near(line("Use the local date.").left, help.x, "painted help");
            let [delete, cancel, save] = ["Delete", "Cancel", "Save"].map(|name| named(&nodes, name));
            near(delete.x, actions.x, "destructive action at the start");
            // The button reports its face. Its default ring takes space
            // on both sides when the action bar lays it out.
            near(right(save) + DEFAULT_RING, right(actions), "main action at the end");
            near(save.x - DEFAULT_RING - right(cancel), m::SPACING, "paired actions");
            assert!(cancel.x - right(delete) > m::SPACING);
            near(line("Delete").baseline, line("Cancel").baseline, "destructive action baseline");
            near(line("Cancel").baseline, line("Save").baseline, "main action baseline");
        }
    }
    let before = lint::nodes(w);
    click_button(w, "Save");
    let after = lint::nodes(w);
    absent(&after, &["Berth 12 is occupied."]);
    assert_eq!(read(w, "Berth input"), "7");
    let removed = named(&before, "Berth 12 is occupied.").height + m::TIGHT;
    near(named(&before, "Availability").y - named(&after, "Availability").y, removed, "clearing an error also removes its gap");
    click_button(w, "Delete");
    assert_eq!(named(&lint::nodes(w), "Berth input").value.as_deref(), Some(""));
    assert!(on(w, |w, _| w.picture.as_ref().unwrap().state["berth"] == ""));
    w.close();
}

#[test]
fn short_labels_save_a_line_without_changing_the_button_names_or_commands() {
    let _lint = Lint::new();
    let hub = sample(RESERVATION);
    let w = &hub.windows[&1];
    let names = ["Previous appointment", "Next appointment", "Show this week"];
    let short = ["Earlier", "Later", "Week"];
    for scale in SCALES {
        for width in [840, 320, 720] {
            let nodes = room(w, width, 560, scale);
            inspect(&nodes, &names, width, 560);
            absent(&nodes, &short);
            let ink = lint::drawn(w, review::drawn_text);
            let first = named(&nodes, names[0]);
            for (full, alternate) in names.into_iter().zip(short) {
                let button = named(&nodes, full);
                near(button.y, first.y, "toolbar button tops");
                let (shown, other) = if width == 320 { (alternate, full) } else { (full, alternate) };
                assert!(!ink.iter().any(|t| t.label == other), "{other:?} still painted at {width}");
                let text = ink.iter().find(|t| t.label == shown).unwrap_or_else(|| panic!("Missing {shown:?} in {ink:?}"));
                assert!(text.rect.left() >= button.x && text.rect.right() <= right(button) && (button.y..bottom(button)).contains(&text.baseline));
            }
            if width == 320 {
                click_button(w, "Next appointment");
                assert_eq!(read(w, "Current page"), "Page 1");
            } else if width == 720 {
                click_button(w, "Previous appointment");
                assert_eq!(read(w, "Current page"), "Page 0");
            }
        }
    }
    w.close();
}

const TRIPS: &str = r#"app Trips {
    state showing = true
    state dock = "Harbor"
    view {
        Workspace(name: "Trip planner", density: .regular, balance: .even) {
            Toolbar(scope: .list, name: "Trip tools") {
                Button("Show details", id: "show", press: () => showing = true)
            }
            Toolbar(scope: .detail, name: "Booking tools") {
                Button("Back to trips", kind: .back, id: "back", press: () => showing = false)
                Button("Folders", kind: .navigate, id: "folders", press: () => showing = false)
                Button("Cancel trip", id: "cancel", press: () => showing = false)
            }
            Pane(.list, name: "Trips pane") {
                Text("Thursday ferry", name: "Trip")
            }
            Pane(.detail, name: "Booking pane", active: showing) {
                Field(dock, name: "Dock", id: "dock", focus: true, change: t => dock = t)
            }
            TabBar(scope: .list, name: "Trip tabs") {
                Button("By date", role: "tab", selected: true, press: () => showing = true)
            }
            TabBar(scope: .detail, name: "Booking tabs") {
                Button("Tickets", role: "tab", selected: true, press: () => showing = true)
            }
        }
    }
}"#;

fn itinerary() -> String {
    TRIPS.replace(".list", ".document").replace(".detail", ".inspector").replace(".regular", ".compact").replace(".even", ".leading")
}

#[test]
fn workspace_keeps_both_panes_until_the_detail_needs_the_whole_tile() {
    let _lint = Lint::new();
    let primary = ["Trips pane", "Trip", "Trip tools", "Show details", "Trip tabs", "By date"];
    let secondary = ["Booking pane", "Dock", "Booking tools", "Cancel trip", "Booking tabs", "Tickets"];
    let document = itinerary();
    for (app, share) in [(TRIPS, 0.5), (document.as_str(), 0.6)] {
        let hub = open_source(app);
        let w = &hub.windows[&1];
        press(w, "select-all");
        on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("Pier 7".into())));
        lint::until_drawn(w, "the edited booking", |w, _| w.picture.as_ref().is_some_and(|p| p.state["dock"] == "Pier 7"));
        for scale in SCALES {
            // The VM sees the room below the menu bar. At exactly 340
            // points both panes still fit in a single column.
            let stacked = 340 + m::MENU_BAR_HEIGHT as u32;
            for (width, height) in [(840, 560), (720, 320), (719, stacked), (719, stacked - 1), (360, 432), (360, 320)] {
                let nodes = room(w, width, height, scale);
                let workspace = part(&nodes, "Group", "Trip planner");
                let booking = part(&nodes, "Group", "Booking pane");
                let dock = part(&nodes, "TextInput", "Dock");
                assert_eq!(dock.value.as_deref(), Some("Pier 7"));
                encloses(workspace, booking);
                encloses(booking, dock);
                absent(&nodes, &["Folders"]);
                inspect(&nodes, &["Cancel trip", "Dock", "Tickets"], width, height);
                assert!(bottom(named(&nodes, "Booking tools")) <= booking.y && bottom(booking) <= named(&nodes, "Booking tabs").y);
                let ink = lint::drawn(w, review::drawn_text);
                let painted = |label: &str| ink.iter().any(|t| t.label == label);
                assert!(painted("Cancel trip") && painted("Tickets"), "{ink:#?}");
                if height < stacked && width < 720 {
                    absent(&nodes, &primary);
                    assert!(!painted("Thursday ferry") && !painted("Show details") && !painted("By date"));
                    assert!(painted("Back to trips"));
                    inspect(&nodes, &["Back to trips", "Cancel trip"], width, height);
                    click_button(w, "Back to trips");
                    let list = lint::nodes(w);
                    absent(&list, &secondary);
                    absent(&list, &["Back to trips", "Folders"]);
                    inspect(&list, &["Show details", "Trip", "By date"], width, height);
                    click_button(w, "Show details");
                    assert_eq!(read(w, "Dock"), "Pier 7");
                    absent(&lint::nodes(w), &primary);
                    continue;
                }
                absent(&nodes, &["Back to trips"]);
                assert!(painted("Thursday ferry") && painted("Show details") && painted("By date") && !painted("Back to trips"));
                let trips = part(&nodes, "Group", "Trips pane");
                encloses(workspace, trips);
                encloses(trips, named(&nodes, "Trip"));
                inspect(&nodes, &["Trip tools", "Booking tools", "Trips pane", "Booking pane", "Trip tabs", "Booking tabs"], width, height);
                assert_eq!(part(&nodes, "Tab", "By date").selected, Some(true));
                if width >= 720 {
                    near(trips.y, booking.y, "parallel pane tops");
                    near(booking.x - right(trips), m::SECTION, "pane gutter");
                    near(trips.width, share * (trips.width + booking.width), "workspace balance");
                } else {
                    assert!(bottom(trips) < booking.y);
                    near(trips.x, booking.x, "stacked pane starts");
                    near(right(trips), right(booking), "stacked pane ends");
                }
            }
        }
        w.close();
    }
}

const FOLDERS: &str = r#"app Mail {
    state browsing = false
    state message = "Draft"
    view {
        Workspace(density: .relaxed, balance: .trailing) {
            Toolbar {
                Button("Browse folders", kind: .navigate, press: () => browsing = !browsing)
                Button("New draft", press: () => message = "")
            }
            Toolbar(scope: .navigator) { Button("Open folder", press: () => browsing = false) }
            Pane(.navigator, name: "Navigation", active: browsing) { Text("Inbox", name: "Folder") }
            Pane(.detail, name: "Mail pane") {
                Field(message, name: "Message", change: t => message = t)
                Button("Go back", kind: .back, press: () => browsing = true)
            }
            TabBar(scope: .navigator) { Button("Favorites", role: "tab", selected: true, press: () => browsing = true) }
        }
    }
}"#;

#[test]
fn the_navigator_replaces_the_message_only_while_browsing_in_a_narrow_window() {
    let _lint = Lint::new();
    let hub = sample(FOLDERS);
    let w = &hub.windows[&1];
    for scale in SCALES {
        for height in [560, 320] {
            let wide = room(w, 840, height, scale);
            absent(&wide, &["Browse folders", "Go back"]);
            let nav = named(&wide, "Navigation");
            let mail = named(&wide, "Mail pane");
            near(mail.x - right(nav), m::SECTION, "navigator gutter");
            near(mail.width, (mail.width + nav.width) * 0.6, "trailing share");
            inspect(&wide, &["Open folder", "Folder", "Message", "Favorites", "New draft"], 840, height);

            let narrow = room(w, 360, height, scale);
            absent(&narrow, &["Navigation", "Open folder", "Folder", "Favorites", "Go back"]);
            inspect(&narrow, &["Browse folders", "Message", "New draft"], 360, height);
            click_button(w, "Browse folders");
            let browsing = lint::nodes(w);
            absent(&browsing, &["Mail pane", "Message", "Go back"]);
            inspect(&browsing, &["Browse folders", "Open folder", "Folder", "Favorites", "New draft"], 360, height);
            let wide = room(w, 840, height, scale);
            inspect(&wide, &["Folder", "Message"], 840, height);
            absent(&wide, &["Browse folders"]);
            let narrow = room(w, 360, height, scale);
            absent(&narrow, &["Mail pane", "Message"]);
            click_button(w, "Open folder");
            let returned = lint::nodes(w);
            absent(&returned, &["Open folder", "Folder", "Favorites"]);
            assert_eq!(named(&returned, "Message").value.as_deref(), Some("Draft"));
        }
    }
    w.close();
}

const PANES: &str = r#"app Accounts {
    state query = ""
    state note = "Pier plans"
    view {
        Panel(density: .compact) {
            Split(balance: .even, density: .regular) {
                Section(title: "Clients", name: "Filter pane") {
                    Field(query, name: "Filter", id: "filter", hint: "Find a client by name, email address or telephone number",
                        compact_hint: "Find a client", change: t => query = t)
                }
                Section(title: "Notes", name: "Notes pane") {
                    Editor(note, id: "notes", name: "Notes editor", change: t => note = t,
                        hint: "Add details", focus: true, size: 16, reveal: 1, reveal_id: 1)
                }
            }
        }
    }
}"#;

static MIXER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| example_file("mixer/app.otalk"));

fn open_source(source: &str) -> Hub {
    let program = Arc::new(compile(Inputs { app: source, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{source}", e.show())));
    let desk = Desktop::new("olo.otalk-layout", "Layout", move || Ok(otalk_runtime::Runtime::new(program.clone())?)).size(840., 560.);
    let mut hub = Hub::new(Arc::new(desk.options), Proxy::new(|_| {}));
    hub.open(None);
    wait(&hub.windows[&1]);
    hub
}

#[test]
fn a_menu_in_a_deep_row_opens_and_runs_only_its_own_command() {
    let _lint = Lint::new();
    // Panel, Rows, its generated Row, ListItem, CommandMenu and Button
    // leave room for 58 ordinary containers. Put them on either side
    // of the list so navigation sees both a shallow and a deep subtree.
    for outer in [false, true] {
        let mut body = if outer { "jobs()" } else { "picker()" }.to_owned();
        let mut parts = String::new();
        for level in 0..58 {
            let group = ["Section", "Row", "Column"][level % 3];
            parts.push_str(&format!("view part{level}() {{ {group} {{ {body} }} }}\n"));
            body = format!("part{level}()");
        }
        let (panel, row) = if outer { (body.as_str(), "picker()") } else { ("jobs()", body.as_str()) };
        let source = format!(
            r#"app Jobs {{
                state picks = 0
                view picker() {{ CommandMenu("More") {{ Button("Load", id: "load", press: () => picks += 1) }} }}
                view job() {{ ListItem(name: "Job", press: () => picks += 10) {{ {row} }} }}
                view jobs() {{ Rows(1, height: 52, name: "Jobs", row: i => job()) }}
                {parts}
                view {{ Panel {{ {panel}; Text("{{picks}}", name: "Picks") }} }}
            }}"#
        );
        let hub = open_source(&source);
        let w = &hub.windows[&1];
        inside(named(&room(w, 840, 560, 1.), "More"), 840, 560);
        click_button(w, "More");
        assert!(lint::drawn(w, |cx| olo_kit::menu::choose_shown(cx, "otalk:load")));
        wait(w);
        assert_eq!(read(w, "Picks"), "1");
        w.close();
    }
}

#[test]
fn a_window_reaches_the_last_nested_row_callback() {
    let _lint = Lint::new();
    // The root view takes one of the twelve VM calls. Each Rows also
    // adds a generated Row, giving 1 + 22 + 40 + 1 = 64 controls.
    let mut body = r#"Text("Dock 7", name: "Destination")"#.to_owned();
    let mut parts = String::new();
    for level in 0..40 {
        parts.push_str(&format!("view part{level}() {{ Section {{ {body} }} }}\n"));
        body = format!("part{level}()");
    }
    for level in 0..11 {
        let height = 64 + 24 * level;
        parts.push_str(&format!("view layer{level}() {{ Rows(1, height: {height}, fill_height: 1, row: i => {body}) }}\n"));
        body = format!("layer{level}()");
    }
    let hub = open_source(&format!("app Orders {{ view {{ Panel {{ {body} }} }} }}\n{parts}"));
    let w = &hub.windows[&1];
    inside(named(&room(w, 840, 560, 1.), "Destination"), 840, 560);
    w.close();
}

#[test]
fn a_stepper_draft_survives_a_resize_that_temporarily_hides_its_pane() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Inventory {
            state trays = 2
            state edits = 0
            view {
                if window.width > 500 {
                    Stepper(trays, to: 30, name: "Trays", id: "trays", focus: true, change: n => { trays = n; edits += 1 })
                }
                Text("{trays}/{edits}", name: "Saved")
            }
        }"#,
    );
    let w = &hub.windows[&1];
    on(w, |_, cx| cx.headless_text_input(TextInputEvent::Insert("13".into())));
    wait(w);
    assert_eq!(read(w, "Trays"), "13");
    absent(&room(w, 330, 320, 1.), &["Trays"]);
    assert_eq!(read(w, "Saved"), "2/0");
    room(w, 840, 560, 1.5);
    assert_eq!(read(w, "Trays"), "13");
    assert_eq!(read(w, "Saved"), "2/0");
    type_key(w, "enter");
    assert_eq!(read(w, "Saved"), "13/1");
    w.close();
}

#[test]
fn split_balance_only_changes_the_widths_of_parallel_panes() {
    let _lint = Lint::new();
    for balance in ["even", "leading", "trailing"] {
        let hub = open_source(&PANES.replace(".even", &format!(".{balance}")));
        let w = &hub.windows[&1];
        for scale in SCALES {
            for (width, height) in [(840, 560), (360, 320), (480, 432), (1280, 800)] {
                let nodes = room(w, width, height, scale);
                inspect(&nodes, &["Filter", "Notes editor"], width, height);
                let (a, b) = (named(&nodes, "Filter pane"), named(&nodes, "Notes pane"));
                let (filter, editor) = (named(&nodes, "Filter"), named(&nodes, "Notes editor"));
                near(a.x, filter.x - m::TEXT_INSET, "filter frame left");
                near(right(a), right(filter) + m::TEXT_INSET, "filter frame right");
                near(b.x, editor.x - scroll_frame(scale), "editor frame left");
                near(right(b), right(editor) + SCROLL_BAR + scroll_frame(scale), "editor frame right");
                if width < 500 {
                    assert!(bottom(a) <= b.y, "{balance}: {a:?}, {b:?}");
                    near(a.x, b.x, "stacked pane insets");
                    near(right(a), right(b), "stacked pane ends");
                    assert!(editor.height >= 48., "{editor:?}");
                } else {
                    assert!(right(a) < b.x, "{balance}: {a:?}, {b:?}");
                    near(a.y, b.y, "parallel pane tops");
                    match balance {
                        "even" => near(a.width, b.width, "even panes"),
                        "leading" => near(a.width, 0.6 * (a.width + b.width), "leading pane share"),
                        _ => near(b.width, 0.6 * (a.width + b.width), "trailing pane share"),
                    }
                }
            }
        }
        w.close();
    }
}

const LEDGER: &str = r#"app Ledger {
    view {
        Panel(density: .regular) {
            ItemList(id: "projects", name: "Projects", density: .compact) {
                ListItem(lead: true, density: .compact) {
                    Text("Mon", name: "Day A")
                    Text("Harbor", name: "Job A")
                    Text("8.00", name: "Hours A", digits: true)
                }
                ListItem(lead: true, density: .compact) {
                    Text("Thursday", name: "Day B")
                    Text("Marina deck and long distance freight schedules", name: "Job B", lines: 3)
                    Text("123.75", name: "Hours B", digits: true)
                }
                ListItem(lead: true, density: .compact) {
                    Text("Fri", name: "Day C")
                    Text("Pier", name: "Job C")
                    Text("0.25", name: "Hours C", digits: true)
                }
            }
        }
    }
}"#;

#[test]
fn the_longest_lead_sets_the_column_and_the_amounts_share_a_right_edge() {
    let _lint = Lint::new();
    let hub = sample(LEDGER);
    let w = &hub.windows[&1];
    for scale in SCALES {
        for (width, height) in ROOMS {
            let nodes = room(w, width, height, scale);
            let rows = [["Day A", "Job A", "Hours A"], ["Day B", "Job B", "Hours B"], ["Day C", "Job C", "Hours C"]];
            let mut prev = 0_f32;
            for row in rows {
                let [day, job, hours] = row.map(|name| named(&nodes, name));
                inspect(&nodes, &row, width, height);
                assert!(right(day) <= job.x + 1. && right(job) <= hours.x + 1., "{day:?} {job:?} {hours:?}");
                near(job.x, named(&nodes, "Job A").x, "aligned project names");
                near(right(hours), right(named(&nodes, "Hours A")), "amounts on the right");
                let top = day.y.min(job.y).min(hours.y);
                assert!(top >= prev - 1., "{row:?} starts at {top}, previous row ends at {prev}");
                prev = bottom(day).max(bottom(job)).max(bottom(hours));
            }
            let lines = lint::drawn(w, review::drawn_lines);
            near(baseline(&lines, "Mon"), baseline(&lines, "8.00"), "first row baseline");
            near(baseline(&lines, "Thursday"), baseline(&lines, "123.75"), "amount on first line");
            let ink = lint::drawn(w, review::drawn_text);
            let end = |name: &str| ink.iter().find(|line| line.label == name).unwrap().rect.right();
            near(end("8.00"), end("123.75"), "painted amount ends");
        }
    }
    w.close();
}

const DAY: &str = r#"app Agenda {
    view {
        Panel {
            Text("Schedule", style: .title, subject: .time)
            DayTrack([DaySpan(540, 600, identity: "dock"), DaySpan(600, 720, free: true)], name: "Availability")
            ItemList {
                ListItem {
                    Text("Wednesday 12 February", style: .heading, name: "Day")
                    DayTrack([DaySpan(540, 600, identity: "dock")], name: "Booked")
                    Text("1 h 00", digits: true, name: "Total")
                }
                ListItem(subject: .event, identity: "dock") { Text("Dock visit", name: "Visit"); Text("09:00", digits: true, name: "Start") }
                ListItem(subject: .task) { Text("Send notes", name: "Notes"); Text("10:00", digits: true, name: "Due") }
            }
            Form { Property("Free before noon", "2 h 00", result: true) }
        }
    }
}"#;

#[test]
fn mixed_rows_reserve_an_icon_column_and_the_day_track_yields_to_the_times() {
    let _lint = Lint::new();
    let mixed = open_source(DAY);
    let same = open_source(&DAY.replace("subject: .event", "subject: .task"));
    let (w, plain) = (&mixed.windows[&1], &same.windows[&1]);
    for scale in SCALES {
        for width in [840, 320, 720] {
            let nodes = room(w, width, 480, scale);
            let repeated = room(plain, width, 480, scale);
            inspect(&nodes, &["Availability", "Day", "Total", "Visit", "Start", "Notes", "Due"], width, 480);
            let [day, total, visit, notes] = ["Day", "Total", "Visit", "Notes"].map(|name| named(&nodes, name));
            near(visit.x, notes.x, "rows with and without a project mark");
            near(right(total), right(named(&nodes, "Due")), "day total and times");
            let single = named(&repeated, "Notes");
            near(single.x, named(&repeated, "Visit").x, "one subject throughout the list");
            assert!(day.x < single.x && single.x < notes.x, "Expected a project column and then an icon column at {width} and {scale}×");
            let full = part(&nodes, "Graph", "Availability");
            let text = full.value.as_deref().unwrap();
            assert!(text.contains("09:00") && text.contains("12:00") && !text.contains("dock"), "{text}");
            if width == 320 {
                absent(&nodes, &["Booked"]);
            } else {
                let track = part(&nodes, "Graph", "Booked");
                assert!(right(day) < track.x && right(track) < total.x, "{day:?} {track:?} {total:?}");
                assert!(track.width > 0. && track.height < full.height);
                assert!(track.value.as_deref().unwrap().contains("10:00"));
            }
        }
    }
    w.close();
    plain.close();
}

#[test]
fn weekday_tracks_share_an_axis_and_larger_outputs_share_their_labels_baseline() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Week {
        view {
            Panel {
                Toolbar(subject: .time) {
                    Text("This week", style: .heading)
                    Text("Total", style: .caption)
                    Text("17 h 30", style: .figure)
                }
                ItemList {
                    ListItem {
                        Text("Friday", style: .heading)
                        DayTrack([DaySpan(540, 600)], name: "First")
                        Text("1 h", digits: true)
                    }
                    ListItem {
                        Text("Wednesday", style: .heading)
                        DayTrack([DaySpan(540, 600)], name: "Second")
                        Text("16 h 30", digits: true)
                    }
                }
                Form { Property("Miles", "6.214 mi", result: true) }
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [480, 320, 840] {
            let nodes = room(w, width, 440, scale);
            let a = part(&nodes, "Graph", "First");
            let b = part(&nodes, "Graph", "Second");
            assert!((named(&nodes, "Wednesday").x - named(&nodes, "Friday").x).abs() < 0.1);
            near(a.x, b.x, "midnight");
            near(right(a), right(b), "end of day");
            assert!(a.width >= m::BUTTON_MIN_WIDTH - 1., "{a:?}");
            let lines = lint::drawn(w, review::drawn_lines);
            for (left, right) in [("This week", "17 h 30"), ("Total", "17 h 30"), ("Miles", "6.214 mi")] {
                assert!((baseline(&lines, left) - baseline(&lines, right)).abs() < 0.51, "{scale}× at {width}: {lines:?}");
            }
        }
    }
    w.close();
}

#[test]
fn a_single_figure_and_its_actions_stay_together_as_the_window_changes() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Count {
        state count = 0
        view {
            Panel {
                Text("{count}", name: "Total", style: .figure, subject: .counter)
                ActionBar {
                    Button("Add one", press: () => count += 1)
                    if count > 1 { Button("Reset", press: () => count = 0) }
                }
                if count == 1 { Button("Reset", press: () => count = 0) }
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    for value in ["0", "1"] {
        for scale in SCALES {
            for (width, height) in [(320, 240), (330, 207), (480, 432), (840, 560), (320, 144)] {
                let nodes = room(w, width, height, scale);
                let labels: &[&str] = if value == "0" { &["Total", "Add one"] } else { &["Total", "Add one", "Reset"] };
                inspect(&nodes, labels, width, height);
                let total = named(&nodes, "Total");
                let add = named(&nodes, "Add one");
                assert_eq!(total.value.as_deref(), Some(value));
                let ink = lint::drawn(w, review::drawn_text);
                near(ink.iter().find(|t| t.label == value).unwrap().size, style::TITLE_SIZE, "figure size");
                near(total.x + total.width / 2., add.x + add.width / 2., "figure and action");
                near(width as f32 / 2., add.x + add.width / 2., "window and action");
                assert!(bottom(total) < add.y && add.y - bottom(total) <= m::SECTION + 1., "{total:?} {add:?}");
                if value == "1" {
                    let reset = named(&nodes, "Reset");
                    near(width as f32 / 2., reset.x + reset.width / 2., "added action");
                    assert!(bottom(add) < reset.y && reset.y - bottom(add) <= m::SECTION + 1., "{add:?} {reset:?}");
                }
            }
        }
        click_button(w, "Add one");
    }
    // On the second increment both buttons occupy the same default bar.
    let nodes = room(w, 320, 240, 1.);
    inspect(&nodes, &["Total", "Add one", "Reset"], 320, 240);
    let add = named(&nodes, "Add one");
    let reset = named(&nodes, "Reset");
    near(add.y, reset.y, "shared action row");
    near(add.x, 320. - right(reset), "action bar margins");
    click_button(w, "Reset");
    let nodes = room(w, 320, 240, 1.);
    absent(&nodes, &["Reset"]);
    assert_eq!(named(&nodes, "Total").value.as_deref(), Some("0"));
    w.close();
}

#[test]
fn empty_guidance_fits_the_well_when_an_editor_takes_most_of_the_window() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Log {
        view {
            Panel {
                ItemList(name: "Entries") {
                    EmptyState(subject: .time) { Text("No entries", style: .heading) }
                }
                Field("Note", name: "Editor", many_lines: true, height: 330)
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for height in [560, 720, 560] {
            let nodes = room(w, 540, height, scale);
            let list = named(&nodes, "Entries");
            let title = named(&nodes, "No entries");
            encloses(list, title);
            separate(list, named(&nodes, "Editor"));
            if height == 560 {
                near(list.y + list.height / 2., title.y + title.height / 2., "compact empty list");
            } else {
                assert!(title.y > list.y + 48. && bottom(title) < bottom(list) - m::SECTION);
            }
        }
    }
    w.close();
}

#[test]
fn a_short_list_centres_a_line_of_text_and_keeps_stepper_buttons_full_size() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Charges {
            state marked = true
            state count = 6
            view {
                Panel(density: .compact) {
                    ItemList(height: 22, name: "Entries") {
                        ListItem(selected: true) {
                            Check(marked, label: "21 Dec 2026 09:00", change: b => marked = b)
                            Text("120 min", digits: true)
                        }
                        ListItem { Text("23 Dec 2026 09:00") }
                        ListItem { Stepper(count, name: "Guests", from: 1, to: 99, change: n => count = n) }
                    }
                    ItemList(height: 22, name: "Rates") {
                        ListItem {
                            Switch(marked, label: "Billable", change: b => marked = b)
                            Text("90 per hour", digits: true)
                        }
                    }
                    ItemList(height: 22, name: "Total") {
                        ListItem { Text("Time"); Space(); Text("2 h", digits: true) }
                    }
                    ItemList(height: 28, name: "Meals") {
                        ListItem {
                            Check(marked, label: "Soup", change: b => marked = b)
                            Stepper(count, name: "Bowls", from: 1, to: 99, change: n => count = n)
                        }
                    }
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for (width, height) in [(408, 204), (330, 207), (840, 560)] {
            let nodes = room(w, width, height, scale);
            let ink = lint::drawn(w, review::drawn_text);
            for (name, labels) in [("Entries", ["21 Dec 2026 09:00", "120 min"]), ("Rates", ["Billable", "90 per hour"]), ("Total", ["Time", "2 h"])] {
                let list = named(&nodes, name);
                for label in labels {
                    let text = ink.iter().find(|t| t.label == label).unwrap_or_else(|| panic!("{label} missing at {width} and {scale}×"));
                    near(text.middle, list.y + list.height / 2., label);
                }
            }
            for label in ["Decrease Bowls", "Bowls", "Increase Bowls"] {
                near(named(&nodes, label).height, m::CONTROL_HEIGHT, label);
            }
        }
    }
    w.close();
}

#[test]
fn compact_rows_keep_interactive_tracks_and_hidden_readings_stay_out_of_the_tree() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Delivery {
        state checked = false
        view {
            Panel {
                Toolbar { Text("33", style: .figure, size: 28, name: "Number") }
                Bar(0.5, name: "Plain", hidden: true)
                Bar(0.5, name: "Steps", steps: 4, hidden: true)
                Bar(0.5, name: "Audio", audio: true, hidden: true)
                ItemList {
                    ListItem {
                        Text("Wednesday 12 February", name: "Day", style: .heading)
                        DayTrack([DaySpan(60, 120)], name: "Edit delivery", press: () => checked = true)
                        Text("1 h 00", digits: true, name: "Total")
                    }
                }
                if checked { Text("Opened") }
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [840, 320] {
            let nodes = room(w, width, 520, scale);
            absent(&nodes, &["Plain", "Steps", "Audio"]);
            inspect(&nodes, &["Day", "Edit delivery", "Total"], width, 520);
            let track = named(&nodes, "Edit delivery");
            assert!(track.clickable && track.width > 0., "{track:?}");
            if width == 320 {
                assert!(track.y >= bottom(named(&nodes, "Day")));
            }
            let ink = lint::drawn(w, review::drawn_text);
            near(ink.iter().find(|t| t.label == "33").unwrap().size, 28., "explicit figure size");
        }
    }
    click_button(w, "Edit delivery");
    named(&lint::nodes(w), "Opened");
    w.close();
}

const FIELDS: &str = r#"app Schedule {
    state date = "Friday"
    state time = "13:30"
    state page = 0
    view {
        Panel(density: .regular) {
            TabBar() {
                Button("Week", id: "week", role: "tab", selected: page == 0, press: () => page = 0)
                Button("Month", id: "month", role: "tab", selected: page == 1, press: () => page = 1)
            }
            Form(labels: .above, density: .regular) {
                FieldRow(density: .regular) {
                    Labeled("Departure date") {
                        Field(date, name: "Date input", id: "date", change: t => date = t)
                    }
                    Labeled("Departure time") {
                        Field(time, name: "Time input", id: "time", change: t => time = t)
                    }
                }
            }
            Text("Friday departure", size: 20, style: .heading, name: "Heading")
        }
    }
}"#;

const EMPTY: &str = r#"app Search {
    view {
        Panel(density: .relaxed) {
            EmptyState() {
                Icon("calendar", name: "Calendar icon", size: 32)
                Text("No bookings", style: .title, name: "Empty title")
                Text("Try another date or check the next month for remaining departures.",
                     name: "Guidance", lines: 4, style: .body)
            }
        }
    }
}"#;

#[test]
fn field_groups_wrap_as_units_and_empty_guidance_grows_on_a_narrow_screen() {
    let _lint = Lint::new();
    let form = sample(FIELDS);
    let empty = sample(EMPTY);
    let w = &form.windows[&1];
    let blank = &empty.windows[&1];
    for scale in SCALES {
        let mut wide_height = 0.;
        for (width, height) in [(840, 560), (480, 432), (360, 320), (320, 320)] {
            let nodes = room(w, width, height, scale);
            inspect(&nodes, &["Departure date", "Date input", "Departure time", "Time input", "Heading"], width, height);
            let (date, time) = (named(&nodes, "Date input"), named(&nodes, "Time input"));
            let (a, b) = (named(&nodes, "Departure date"), named(&nodes, "Departure time"));
            assert!(bottom(a) <= date.y + 1. && bottom(b) <= time.y + 1., "{nodes:#?}");
            near(a.x, date.x - m::TEXT_INSET, "date label and frame");
            near(b.x, time.x - m::TEXT_INSET, "time label and frame");
            near(date.width, time.width, "equal field widths");
            if width >= 480 {
                near(a.y, b.y, "parallel labels");
                near(date.y, time.y, "parallel fields");
                assert!(right(date) + m::TEXT_INSET < time.x - m::TEXT_INSET);
            } else {
                near(date.x, time.x, "stacked fields");
                assert!(bottom(date) <= b.y + 1., "{date:?} overlaps {b:?}");
            }
            let nodes = room(blank, width, height, scale);
            inspect(&nodes, &["Calendar icon", "Empty title", "Guidance"], width, height);
            let help = named(&nodes, "Guidance");
            let ink = lint::drawn(blank, review::drawn_text);
            let title = ink.iter().find(|t| t.label == "No bookings").unwrap();
            near((title.rect.left() + title.rect.right()) / 2., width as f32 / 2., "empty title centre");
            assert!(bottom(named(&nodes, "Empty title")) <= help.y + 1.);
            if width == 840 {
                wide_height = help.height;
            } else if width <= 360 {
                assert!(help.height > wide_height, "Guidance needs another line at {width}: {help:?}");
            }
        }
    }
    press(w, "otalk:month");
    wait(w);
    assert_eq!(on(w, |w, _| w.picture.as_ref().unwrap().state["page"].as_i64()), Some(1));
    w.close();
    blank.close();
}

const LIST: &str = r#"app Tickets {
    state ticket = 0
    view {
        Column(gap: 8, pad: 12, grow: 1) {
            Button("Last ticket", id: "last", press: () => ticket = 9999)
            Rows(id: "tickets", name: "Tickets", grow: 1, count: 10000, height: 26,
                bring: ticket, row: i => Text("Ticket {i}", name: "Booking {i}"))
        }
    }
}"#;

const TABLE: &str = r#"app Report {
    state address = ""
    view {
        Column(gap: 8, pad: 12, grow: 1) {
            Table(id: "grid", name: "Schedule", rows: 10000, columns: 80, grow: 1,
                row_height: 28, column_width: 120, widths: [88.0, 132.0], heights: [26.0, 34.0],
                heading: c => Text("Day {c}"), side: r => Text("Row {r}"),
                heading_height: 26, side_width: 60,
                cell: (r,c) => Text("Slot {r} {c}"),
                pick: p => address = "{p.row} {p.column}", bring_row: 0, bring_column: 0)
            Text(address, name: "Position")
        }
    }
}"#;

fn part<'a>(nodes: &'a [UiNode], role: &str, name: &str) -> &'a UiNode {
    nodes.iter().find(|n| !n.offscreen && n.role == role && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("No {role} named {name} in {nodes:#?}"))
}

fn bounded(window: &Native) {
    let count = on(window, |w, _| w.picture.as_ref().unwrap().view.walk().count());
    assert!((3..2500).contains(&count), "The viewport requested {count} controls for 10,000 rows");
}

#[test]
fn variable_cells_track_their_headers_and_bring_does_not_realize_the_whole_list() {
    let _lint = Lint::new();
    let tickets = sample(LIST);
    let table = sample(TABLE);
    let list = &tickets.windows[&1];
    let grid = &table.windows[&1];
    for scale in SCALES {
        for (width, height) in [(320, 176), (480, 432), (840, 560), (1280, 800)] {
            let nodes = room(grid, width, height, scale);
            bounded(grid);
            let first = part(&nodes, "Cell", "Slot 0 0");
            let second = part(&nodes, "Cell", "Slot 1 0");
            let first_row = part(&nodes, "Row", "Row 1");
            let second_row = part(&nodes, "Row", "Row 2");
            let day = part(&nodes, "ColumnHeader", "Day 0");
            let side = part(&nodes, "RowHeader", "Row 0");
            near(day.x, first.x, "first column origin");
            near(day.width, first.width, "first column width");
            near(bottom(day), first.y, "heading bottom");
            near(side.y, first.y, "row heading top");
            near(right(side), first.x, "side column edge");
            near(first.width, 88., "explicit first width");
            near(first_row.height, 26., "explicit first height");
            near(second_row.y, bottom(first_row), "second row origin");
            // The agent sees only the part above the horizontal scrollbar.
            let viewport_bottom = bottom(part(&nodes, "Table", "Schedule")) - scroll_frame(scale) - SCROLL_BAR;
            near(bottom(second_row), (second_row.y + 34.).min(viewport_bottom), "visible second row");
            for (row, cell, header) in [(first_row, first, side), (second_row, second, part(&nodes, "RowHeader", "Row 1"))] {
                near(row.y, cell.y, "cell top");
                near(row.y, header.y, "row header top");
                near(row.height, cell.height, "visible cell height");
                near(row.height, header.height, "visible row header height");
            }
            if width >= 480 {
                near(second_row.height, 34., "explicit second height");
                let third = part(&nodes, "Row", "Row 3");
                near(third.y, bottom(second_row), "third row origin");
                near(third.height, 28., "default row height");
                let next = part(&nodes, "Cell", "Slot 0 1");
                near(right(first), next.x, "second column origin");
                near(next.width, 132., "second column width");
                near(part(&nodes, "ColumnHeader", "Day 1").x, next.x, "second header origin");
            }
            let nodes = room(list, width, height, scale);
            bounded(list);
            let first = named(&nodes, "Booking 0");
            let second = named(&nodes, "Booking 1");
            near(second.y - first.y, 26., "virtual row stride");
        }
    }
    press(list, "otalk:last");
    lint::until_drawn(list, "the last requested ticket", |w, _| w.picture.as_ref().is_some_and(|picture| picture.view.walk().any(|node| node.label() == "Booking 9999")));
    wait(list);
    for (width, height) in [(840, 560), (360, 320)] {
        let nodes = room(list, width, height, 1.5);
        assert!(!nodes.iter().any(|n| n.name.as_deref() == Some("Booking 0")));
        assert!(on(list, |w, _| w.controls.offsets()["tickets"].1.abs()) > 200_000.);
        bounded(list);
    }
    type_key(grid, "tab");
    type_key(grid, "ctrl-end");
    assert_eq!(read(grid, "Position"), "9999 79");
    assert_eq!(part(&lint::nodes(grid), "Cell", "Slot 9999 79").selected, Some(true));
    bounded(grid);
    list.close();
    grid.close();
}

const WIDGETS: &str = r#"app Counter {
    state enabled = true
    state chosen = 0
    state gain = 0.5
    state note = "Friday"
    view {
        Title("Workshop")
        Column(grow: 1, gap: 8, pad: 12, align: .stretch, justify: .start, wrap: false,
               scroll: false, scroll_x: false) {
            Row(gap: 10, align: .center, justify: .between, wrap: true, scroll: false, scroll_x: false) {
                Check(enabled, label: "Include", change: v => enabled = v)
                Switch(enabled, label: "Active", change: v => enabled = v)
                Space()
                Button("Unavailable", disabled: true)
            }
            Choices(["List", "Grid", "Days"], chosen, name: "Grouping", change: i => chosen = i)
            Line()
            Slider(gain, name: "Volume", from: -1.0, to: 1.0, step: 0.25, change: n => gain = n)
            Bar(share: 0.75, name: "Uploaded")
            Field(note, id: "reference", name: "Reference", size: 15, mono: true, bare: true,
                  at_end: true, many_lines: false, secret: false, path: true, change: s => note = s)
            Field(note, id: "description", name: "Description", many_lines: true, height: 56, change: s => note = s)
            Rich() {
                Span("Units", name: "Legend", weight: 600, size: 14, color: theme.text, mono: false, align: .start, digits: false, lines: 1)
                Span("  4", name: "Units", align: .end, digits: true)
            }
            Text("In preparation", role: "status", value: "Ready", name: "Stage", tip: "Delivery stage")
        }
    }
}"#;

const HINTS: &str = r#"app Cards {
    state count = 0
    state last = ""
    view {
        Column(grow: 1, gap: 12, pad: 12, align: .start, justify: .start, name: "Cards") {
            Column(width: 248, height: 72, min_width: 144, max_width: 252, min_height: 48, max_height: 76, shrink: 0,
                   fill: theme.raised, border: theme.line, border_width: 1, clip: true, name: "Card",
                   margin: 4, pad_x: 10, pad_y: 8) {
                Text("Open", name: "Card title", style: .body, weight: 650, size: 16, mono: false,
                     color: theme.text, align: .center, lines: 1, fill_width: 1, fill_height: 0.5)
            }
            Row(align: .baseline, justify: .center, gap: 10, margin_x: 4, margin_y: 2,
                pad_top: 2, pad_bottom: 3, pad_left: 6, pad_right: 7) {
                Text("Inbox", name: "Inbox action", id: "inbox", selected: true, hover: theme.hover, role: "button",
                     press: () => count += 1, double_press: () => count += 2,
                     context: ["Open", "Move"], choose: i => count = i, drag: "inbox",
                     margin_top: 3, margin_bottom: 4, margin_left: 5, margin_right: 6)
                Text("Done", id: "done", name: "Complete", drop: s => last = s)
            }
            Row(align: .end, justify: .end, fill_width: 1) {
                Text("Decorative only", hidden: true)
                Text("Away only", away: true)
                Text("{count}", style: .figure, name: "Counter value", digits: true)
            }
            Row(scroll_x: true, height: 44, fill_width: 1, name: "Horizontal", id: "strip") {
                Text("A long strip", width: 1600, shrink: 0)
            }
            Column(scroll: true, grow: 1, fill_width: 1, name: "Vertical", id: "scroll") {
                Text("First stop")
                Space(height: 960, shrink: 0)
                Text("Last stop")
            }
        }
    }
}"#;

#[test]
fn legacy_size_hints_accessibility_and_scrollers_still_reach_the_native_controls() {
    let _lint = Lint::new();
    let cards = sample(HINTS);
    let widgets = sample(WIDGETS);
    let c = &cards.windows[&1];
    let w = &widgets.windows[&1];
    for scale in SCALES {
        for (width, height) in [(360, 560), (840, 560)] {
            let nodes = room(c, width, height, scale);
            let card = named(&nodes, "Card");
            near(card.width, 248., "explicit card width");
            near(card.height, 72., "explicit card height");
            let title = named(&nodes, "Card title");
            assert!(card.x < title.x && right(title) < right(card) && card.y < title.y && bottom(title) < bottom(card));
            assert!(!nodes.iter().any(|n| matches!(n.name.as_deref(), Some("Away only" | "Decorative only"))));
            assert_eq!(named(&nodes, "Inbox action").selected, Some(true));
            let (horizontal, vertical) = (named(&nodes, "Horizontal"), named(&nodes, "Vertical"));
            separate(horizontal, vertical);
            assert!(on(c, |w, _| {
                let offsets = w.controls.offsets();
                offsets.contains_key("strip") && offsets.contains_key("scroll")
            }));
            let nodes = room(w, width, height, scale);
            let disabled = part(&nodes, "Button", "Unavailable");
            assert!(!disabled.enabled);
            assert_eq!(part(&nodes, "Status", "Stage").value.as_deref(), Some("Ready"));
            let reference = part(&nodes, "TextInput", "Reference");
            let description = part(&nodes, "TextInput", "Description");
            assert_eq!(reference.value.as_deref(), Some("Friday"));
            assert_eq!(description.value.as_deref(), Some("Friday"));
            separate(reference, description);
            near(reference.height, m::CONTROL_HEIGHT, "bare field height");
            near(description.height + 2. * scroll_frame(scale), 56., "multiline field including its frame");
        }
    }
    let at = center(c, "Inbox action");
    click_at(c, at, olo_kit::MouseButton::Left, true);
    click_at(c, at, olo_kit::MouseButton::Left, false);
    wait(c);
    assert_eq!(read(c, "Counter value"), "1");
    c.close();
    w.close();
}

const CUSTOM: &str = r#"app Custom {
    state city = "Portland"
    state count = 0
    view {
        Panel(density: .relaxed) {
            Form(labels: .beside, density: .compact) {
                Labeled("Destination") { Field(city, name: "City", change: t => city = t) }
            }
            ActionBar(position: .start) {
                Button("First", press: () => count += 1)
                Button("Second", press: () => count += 2)
            }
            ActionBar(position: .spread) {
                Button("Previous", press: () => count -= 1)
                Button("Continue", press: () => count += 1)
            }
        }
    }
}"#;

#[test]
fn position_density_and_label_preferences_have_a_measurable_effect() {
    let _lint = Lint::new();
    for (density, inset, gap) in [("compact", m::WINDOW_INSET, m::STACK), ("regular", m::WINDOW_INSET, m::SPACING), ("relaxed", m::SECTION, m::WINDOW_INSET)] {
        let hub = open_source(&CUSTOM.replace(".relaxed", &format!(".{density}")));
        let w = &hub.windows[&1];
        let nodes = room(w, 840, 560, 1.25);
        let label = named(&nodes, "Destination");
        let city = named(&nodes, "City");
        assert!(right(label) <= city.x);
        let (first, second) = (named(&nodes, "First"), named(&nodes, "Second"));
        let (prev, next) = (named(&nodes, "Previous"), named(&nodes, "Continue"));
        assert!(first.x < second.x && second.x < 420., "Start alignment at {density}: {first:?}, {second:?}");
        assert!(prev.x < 280. && next.x >= 560., "Spread alignment at {density}: {prev:?}, {next:?}");
        near(first.y, second.y, "start bar");
        near(prev.y, next.y, "spread bar");
        near(first.x, inset, "panel inset");
        near(second.x - right(first), gap, "button spacing");
        near(prev.y - bottom(first), m::WINDOW_INSET, "space above the action bar");
        w.close();
    }
}

// Each of these containers can override its inherited density.
const DENSITY: &str = r#"app Orders {
    state destination = "Dock 7"
    view {
        Panel(density: .regular) {
            Toolbar(density: .regular) {
                Button("Reset", press: () => destination = "")
                Text("Orders", emphasis: true)
            }
            Split(density: .regular) {
                Section(title: "Shipping", density: .regular) {
                    Form(density: .regular) {
                        FieldRow(density: .regular) {
                            Labeled("Destination") { Field(destination, change: t => destination = t) }
                        }
                    }
                }
                ItemList(density: .regular) {
                    ListItem(density: .regular) { Text("Crates"); Text("20", digits: true) }
                }
            }
            ActionBar(density: .regular) {
                Button("Use pickup point", press: () => destination = "Warehouse")
            }
        }
    }
}"#;

const CARGO: &str = r#"app Cargo {
    state filter = "Pier"
    state shipment = 1
    state mode = 0
    view {
        Panel {
            Toolbar(subject: .search) {
                Field(filter, name: "Find a shipment", search: true, change: t => filter = t)
                CommandMenu("More actions") {
                    Button("Clear selection", press: () => shipment = -1)
                    Button("Show all shipments", press: () => filter = "")
                }
            }
            Choices(["Local", "All"], mode, name: "Region", presentation: .auto, change: i => mode = i)
            Choices(["Arrival", "Departure"], mode, name: "Direction", presentation: .segments, change: i => mode = i)
            Choices(["Today", "Tomorrow"], mode, name: "Day", presentation: .menu, change: i => mode = i)
            DataTable(headings: ["Destination", "Crates", "Status"], primary_column: 0, state_column: 2,
                records: [["Pier 7", "12", "Loading"], ["Pier 9", "3", "Late"], ["Pier 6", "8", "Cancelled"], ["Pier 2", "5", "Delivered"], ["Wharf", "1", "Loading"]],
                states: [.normal, .warning, .error, .complete, .normal],
                keys: ["oak", "pine", "ash", "fir", "elm"], selected: shipment, select: i => shipment = i,
                query: filter, unsortable: [1], empty: "No shipments found.", id: "cargo", name: "Shipments")
        }
    }
}"#;

const MANIFEST: &str = r#"app Warehouse {
    state dock = "South"
    state crates = 9
    view {
        Panel {
            Dashboard(density: .regular, name: "Totals") {
                Metric("Crates", "{crates}", detail: "Received", name: "Crate count")
                Metric("Pallets", "48", detail: "In storage", name: "Pallet count")
                Metric("Tons", "37.25", detail: "In transit", name: "Weight")
            }
            Form {
                Property("Operator", "Harbor Transit", name: "Carrier")
                Labeled("Dock") { Field(dock, name: "Dock input", change: t => dock = t) }
                Property("Daily shipment count", "{crates} units", name: "Daily count")
            }
            ActionBar { Button("Receive shipment", press: () => crates += 120) }
        }
    }
}"#;

#[test]
fn dashboard_wraps_whole_metrics_and_properties_share_the_input_column() {
    let _lint = Lint::new();
    let hub = sample(MANIFEST);
    let w = &hub.windows[&1];
    let mut crates = 9;
    for scale in SCALES {
        for (width, columns) in [(840, 3), (480, 2), (320, 1), (720, 3)] {
            let nodes = room(w, width, 680, scale);
            let groups = ["Crate count", "Pallet count", "Weight"];
            inspect(&nodes, &groups, width, 680);
            let dashboard = part(&nodes, "Group", "Totals");
            let expected = (dashboard.width - (columns - 1) as f32 * m::SPACING) / columns as f32;
            let ink = lint::drawn(w, review::drawn_text);
            let line = |name: &str| ink.iter().find(|t| t.label == name).unwrap_or_else(|| panic!("Missing {name:?} in {ink:?}"));
            let count = crates.to_string();
            let readings = [("Crates", count.as_str(), "Received"), ("Pallets", "48", "In storage"), ("Tons", "37.25", "In transit")];
            for (i, (label, value, detail)) in readings.iter().copied().enumerate() {
                let group = part(&nodes, "Group", groups[i]);
                encloses(dashboard, group);
                near(group.width, expected, "metric width");
                near(group.x, dashboard.x + (i % columns) as f32 * (expected + m::SPACING), "metric column");
                if i < columns {
                    near(group.y, dashboard.y, "first row");
                } else {
                    near(group.y - bottom(named(&nodes, groups[i - columns])), m::SPACING, "wrapped dashboard row");
                }
                let reading = nodes.iter().find(|n| n.name.as_deref() == Some(label) && n.value.as_deref() == Some(value)).unwrap_or_else(|| panic!("Missing {label} reading {value}"));
                encloses(group, reading);
                let (caption, number, note) = (line(label), line(value), line(detail));
                assert!(caption.baseline < number.baseline && number.baseline < note.baseline);
                near(caption.left, number.left, "metric caption and reading");
                near(note.left, number.left, "metric detail and reading");
                near(number.baseline, line(readings[i / columns * columns].1).baseline, "readings on the same row");
            }
            inspect(&nodes, &["Carrier", "Dock input", "Daily count", "Receive shipment"], width, 680);
            let dock = named(&nodes, "Dock input");
            let daily = format!("{crates} units");
            for (label, value) in [("Operator", "Harbor Transit"), ("Daily shipment count", daily.as_str())] {
                let reading = line(value);
                near(reading.left, dock.x - m::TEXT_INSET, "read-only value and input frame");
                if width == 320 {
                    near(line(label).left, reading.left, "stacked property");
                    assert!(line(label).baseline < reading.baseline);
                } else {
                    assert!(line(label).rect.right() < reading.left);
                    near(line(label).baseline, reading.baseline, "property baseline");
                }
            }
            if width == 480 {
                click_button(w, "Receive shipment");
                crates += 120;
                let updated = lint::drawn(w, review::drawn_text);
                let number = updated.iter().find(|t| t.label == crates.to_string()).unwrap();
                near(number.left, line(&count).left, "updated reading");
                assert!(updated.iter().any(|t| t.label == format!("{crates} units")));
            }
        }
    }
    w.close();
}

#[test]
fn table_clicks_keep_the_pressed_button_and_the_record_under_it() {
    use olo_kit::MouseButton::{Left, Middle};
    let _lint = Lint::new();
    let hub = sample(
        r#"app Parcels {
        state query = ""
        state selected = -1
        view {
            Panel {
                Button("Filter", id: "filter", press: () => query = "Bay")
                Text("{selected}", name: "Selected")
                DataTable(["Place"], [["Dock"], ["Bay"]], query: query, select: i => selected = i, id: "parcels", name: "Parcels")
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    let original = room(w, 360, 432, 1.5);
    let at = |node: &UiNode| olo_kit::point(px(node.x + node.width / 2.), px(node.y + node.height / 2.));
    let dock = at(part(&original, "Cell", "Dock"));
    let header = at(part(&original, "ColumnHeader", "Place"));
    for point in [header, dock] {
        click_at(w, point, Middle, true);
        click_at(w, point, Middle, false);
        wait(w);
    }
    assert_eq!(read(w, "Selected"), "-1");
    near(part(&lint::nodes(w), "Cell", "Dock").y, part(&original, "Cell", "Dock").y, "middle click must not sort");
    click_at(w, dock, Left, true);
    click_at(w, dock, Middle, false);
    wait(w);
    assert_eq!(read(w, "Selected"), "-1");
    assert!(on(w, |w, _| w.controls.selecting()));
    press(w, "otalk:filter");
    wait(w);
    let bay = at(part(&lint::nodes(w), "Cell", "Bay"));
    near(f32::from(dock.y), f32::from(bay.y), "filter replaces the first row");
    click_at(w, dock, Left, false);
    wait(w);
    assert_eq!(read(w, "Selected"), "-1");
    assert!(!on(w, |w, _| w.controls.selecting()));
    click_at(w, bay, Left, true);
    click_at(w, bay, Left, false);
    wait(w);
    assert_eq!(read(w, "Selected"), "1");
    w.close();
}

#[test]
fn a_meter_beside_two_controls_shares_their_row_centers() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Mixer {
        state source = 0
        state gain = 20
        view {
            Panel(density: .compact) {
                Row(gap: 12, align: .center) {
                    Column(width: 112, gap: 6, align: .start) {
                        Choices(["Mic", "Line"], source, name: "Input", presentation: .menu, change: i => source = i)
                        Stepper(gain, from: 0, to: 100, name: "Level", change: i => gain = i)
                    }
                    Toolbar(grow: 1, density: .compact) {
                        Slider(gain, from: 0, to: 100, step: 1, name: "Gain", change: i => gain = round(i))
                        Text("{gain} dB", name: "Reading")
                    }
                }
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [560, 346] {
            let nodes = room(w, width, 220, scale);
            inspect(&nodes, &["Level", "Input", "Reading", "Gain"], width, 220);
            let lines = lint::drawn(w, review::drawn_lines);
            near(baseline(&lines, "Mic"), baseline(&lines, "Gain"), "meter title");
            near(baseline(&lines, "Gain"), baseline(&lines, "20 dB"), "meter reading");
            let center = |n: &UiNode| n.y + n.height / 2.;
            near(center(named(&nodes, "Level")), center(named(&nodes, "Gain")), "adjustment");
        }
    }
    w.close();
}

const READINGS: &str = r#"app Readings {
    view {
        Panel {
            Toolbar(name: "Deck") {
                Bar(share: 0.25, steps: 4, name: "Spanish phrases")
                Text("1 of 4 remembered", name: "Progress")
            }
            FieldRow {
                Toolbar { Bar(share: 0.3, audio: true, name: "Left"); Text("30%", name: "Left output", style: .figure) }
                Toolbar { Bar(share: 0.8, audio: true, name: "Right"); Text("80%", name: "Right output", style: .figure) }
            }
            Toolbar {
                Bar(share: 0.9, name: "Files copied from the backup volume")
                Text("900 of 1000 files copied", name: "Long status")
            }
        }
    }
}"#;

#[test]
fn status_and_label_sit_above_both_ends_of_the_track() {
    let _lint = Lint::new();
    let hub = sample(READINGS);
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [840, 330, 360, 720] {
            let nodes = room(w, width, 480, scale);
            let ink = lint::drawn(w, review::drawn_text);
            let line = |s: &str| ink.iter().find(|t| t.label == s).unwrap_or_else(|| panic!("Missing {s} at {width} {scale}× in {ink:?}"));
            for (label, name, text) in [("Spanish phrases", "Progress", "1 of 4 remembered"), ("Left", "Left output", "30%"), ("Right", "Right output", "80%")] {
                let track = part(&nodes, "ProgressBar", label);
                let status = named(&nodes, name);
                let (title, value) = (line(label), line(text));
                near(title.baseline, value.baseline, "status baseline");
                near(title.left, track.x, "title and track start");
                near(right(status), right(track), "status and track end");
                near(track.y - value.baseline, olo_kit::widgets::BASELINE_TO_BAR, "baseline to track");
                assert!(title.rect.right() + m::TIGHT <= value.left);
                separate(status, track);
            }
            let deck = part(&nodes, "ProgressBar", "Spanish phrases");
            assert_eq!(deck.value.as_deref(), Some("25%"));
            near(deck.width, width as f32 - 2. * m::WINDOW_INSET, "full width track");
            let left = part(&nodes, "ProgressBar", "Left");
            let right_bar = part(&nodes, "ProgressBar", "Right");
            assert_eq!(left.value.as_deref(), Some("30%"));
            assert_eq!(right_bar.value.as_deref(), Some("80%"));
            near(right_bar.x - right(left), m::SECTION, "channels");
            near(left.width, right_bar.width, "equal channels");
            let long = part(&nodes, "ProgressBar", "Files copied from the backup volume");
            near(long.width, deck.width, "full track after a long status");
            assert!(line("900 of 1000 files copied").baseline < long.y);
            if width <= 360 {
                // The review keeps 28 characters of each label. Its ink
                // bounds still cover the full line.
                let title = line("Files copied from the backup");
                let expected = style::text_width("Files copied from the backup volume", style::PLAIN_SIZE, style::ui_font(olo_kit::FontWeight::NORMAL));
                near(title.rect.right() - title.left, f32::from(expected), "unclipped long title");
                assert!(title.baseline < line("900 of 1000 files copied").baseline);
            }
        }
    }
    w.close();
}

const UTILITIES: &str = r#"app Utilities {
    state row = 0
    view {
        Panel {
            Keypad(columns: 2, name: "Keys") {
                Button("One", press: () => row = 0)
                Button("Two", press: () => row = 1)
            }
            Trend([0.0, 0.5, 25.0, 42.0], name: "CPU")
            Breakdown(["Music", "Pictures"], [1024, 256], selected: row, select: i => row = i, total: 2048, name: "Usage")
            Preview("", name: "Capture")
            Text("{row}", name: "Chosen")
        }
    }
}"#;

#[test]
fn the_keypad_and_storage_list_keep_their_callbacks_across_scale_changes() {
    let _lint = Lint::new();
    let hub = sample(UTILITIES);
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [840, 330, 720] {
            let nodes = room(w, width, 560, scale);
            let (one, two) = (named(&nodes, "One"), named(&nodes, "Two"));
            near(one.width, two.width, "key width");
            near(one.height, two.height, "key height");
            assert!(right(one) + m::TIGHT <= two.x + 1.);
            inspect(&nodes, &["Keys", "CPU", "Usage", "Capture", "Chosen"], width, 560);
            assert_eq!(named(&nodes, "CPU").value.as_deref(), Some("42%"));
            click_button(w, "Two");
            assert_eq!(read(w, "Chosen"), "1");
            click_button(w, "Music");
            assert_eq!(read(w, "Chosen"), "0");
        }
    }
    w.close();
}

const DOWNLOAD: &str = r#"app Download {
    state copied = 250000000
    state stops = 0
    state kept = 0
    state removed = 0
    view {
        Panel {
            Progress("Copying", copied, 1000000000, id: "copy", name: "Transfer", cancel: () => stops += 1)
            Button("Finish copy", press: () => copied = 1000000000)
            Text("Stops {stops}", name: "Stop count")
            Confirmation("Delete the local copy?", action: "Delete downloaded file", id: "remove", name: "Removal",
                detail: "You can download the file again from the original archive.",
                cancel_label: "Keep downloaded file", accept: () => removed += 1, cancel: () => kept += 1)
            Text("{kept} kept, {removed} removed", name: "Decisions")
        }
    }
}"#;

#[test]
fn progress_and_confirmation_keep_their_own_actions_when_the_buttons_wrap() {
    let _lint = Lint::new();
    let hub = sample(DOWNLOAD);
    let w = &hub.windows[&1];
    let keep = "Keep downloaded file";
    let remove = "Delete downloaded file";
    for scale in SCALES {
        for width in [840, 320, 480] {
            let nodes = room(w, width, 560, scale);
            inspect(&nodes, &["Transfer", "Finish copy", "Stop count", "Removal", "Decisions"], width, 560);
            let progress = part(&nodes, "Group", "Transfer");
            let bar = part(&nodes, "ProgressBar", "Copying");
            let count = named(&nodes, "Copying progress");
            let cancel = named(&nodes, "Cancel");
            assert_eq!(bar.value.as_deref(), Some("25%"));
            assert_eq!(count.value.as_deref(), Some("250000000 of 1000000000"));
            for node in [bar, count, cancel] {
                encloses(progress, node);
            }
            inspect(&nodes, &["Copying", "Copying progress", "Cancel", keep, remove], width, 560);
            let decision = part(&nodes, "Group", "Removal");
            let (first, last) = (named(&nodes, keep), named(&nodes, remove));
            encloses(decision, first);
            encloses(decision, last);
            let ink = lint::drawn(w, review::drawn_text);
            for label in ["250000000 of 1000000000", "Cancel", "Delete the local copy?", keep, remove] {
                assert!(ink.iter().any(|t| t.label == label), "Missing {label:?} at {width} in {ink:?}");
            }
            if width == 320 {
                assert!(bottom(bar) <= cancel.y && bottom(first) <= last.y, "{nodes:#?}");
            } else {
                near(right(count), right(bar), "count and track ends");
                near(count.y + count.height + olo_kit::widgets::STATUS_GAP, bar.y, "count above track");
                near((count.y + bottom(bar)) / 2., cancel.y + cancel.height / 2., "meter and button");
                near(first.y, last.y, "confirmation actions");
            }
        }
    }
    room(w, 320, 560, 1.5);
    type_key(w, "enter");
    assert_eq!(read(w, "Decisions"), "1 kept, 0 removed");
    click_button(w, remove);
    assert_eq!(read(w, "Decisions"), "1 kept, 1 removed");
    click_button(w, keep);
    assert_eq!(read(w, "Decisions"), "2 kept, 1 removed");
    assert_eq!(read(w, "Stop count"), "Stops 0");
    click_button(w, "Cancel");
    assert_eq!(read(w, "Stop count"), "Stops 1");
    assert_eq!(read(w, "Decisions"), "2 kept, 1 removed");
    click_button(w, "Finish copy");
    let finished = lint::nodes(w);
    absent(&finished, &["Cancel"]);
    assert_eq!(part(&finished, "ProgressBar", "Copying").value.as_deref(), Some("100%"));
    assert_eq!(read(w, "Copying progress"), "1000000000 of 1000000000");
    w.close();
}

// A shared argument is one contract. Rows.height and Slider.value
// override that contract, so each also needs its own native example.
fn property(element: &otalk_lang::library::Element, index: usize) -> String {
    let name = element.args[index].name.as_ref();
    let common = index >= element.own && library().every.iter().any(|(n, _, _)| *n == name);
    let owner = if common { "every" } else { element.name.as_ref() };
    format!("{owner}.{name}")
}

fn option(element: &otalk_lang::library::Element, kind: &str, case: &str) -> String {
    if matches!(kind, "Density" | "PaneBalance" | "PaneKind" | "ItemState") { format!("{}.{kind}.{case}", element.name) } else { format!("{kind}.{case}") }
}

fn choices(ty: &Type) -> Option<&'static otalk_lang::types::Enum> {
    let item = if let Type::List(item) = ty { item.as_ref() } else { ty };
    let Type::Enum(kind) = item else { return None };
    Some(&library().types.enums[*kind as usize])
}

fn expected() -> BTreeSet<String> {
    let lib = library();
    let mut required = BTreeSet::new();
    for element in &lib.elements {
        required.insert(element.name.to_string());
        for (index, arg) in element.args.iter().enumerate() {
            required.insert(property(element, index));
            if let Some(options) = choices(&arg.ty) {
                for (case, _) in &options.cases {
                    required.insert(option(element, &options.name, case));
                }
            }
        }
    }
    required
}

// The VM moves handlers to the buttons people press. A disabled button
// with the expected caption alone gives no evidence of a callback.
fn generated_buttons(seen: &mut BTreeSet<String>, owner: &otalk_runtime::Node, buttons: &[otalk_runtime::Node]) {
    for button in buttons.iter().filter(|b| b.kind == "Button" && b.callbacks.contains_key("press")) {
        for action in ["accept", "cancel"] {
            if button.key == format!("{}/{action}", owner.key) {
                seen.insert(format!("{}.{action}", owner.kind));
            }
        }
    }
}

fn observe(seen: &mut BTreeSet<String>, view: &otalk_runtime::View) {
    let lib = library();
    for node in view.walk() {
        let element = lib.elements.iter().find(|e| e.name.as_ref() == node.kind).expect("Published control missing from the compiler registry");
        seen.insert(node.kind.clone());
        for key in node.props.keys().chain(node.callbacks.keys()) {
            // Both Stepper handlers reach the native entry through change.
            let argument = if node.kind == "Stepper" && key == "change" && node.props.get("live") == Some(&Value::Bool(true)) { "edit" } else { key };
            let Some(index) = element.arg(argument) else { continue };
            if node.kind == "DataTable" && key == "selected" && node.props.get("selected_record") != node.props.get(key) {
                continue;
            }
            seen.insert(property(element, index));
            if let Some(options) = choices(&element.args[index].ty) {
                let value = &node.props[key];
                for choice in value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice) {
                    seen.insert(option(element, &options.name, choice.as_str().expect("A layout choice must have a name")));
                }
            }
        }
        match node.kind.as_str() {
            "Confirmation" => {
                for bar in node.children.iter().filter(|child| child.kind == "ActionBar") {
                    generated_buttons(seen, node, &bar.children);
                }
            }
            "Progress" => generated_buttons(seen, node, &node.children),
            "DataTable" => {
                let count = |key: &str| node.props.get(key).and_then(Value::as_u64).unwrap_or_default();
                if node.props.get("has_keys") == Some(&Value::Bool(true)) {
                    seen.insert("DataTable.keys".into());
                }
                // The table publishes only the states in visible cells.
                assert!(!node.props.contains_key("states"));
                if node.props.get("has_states") == Some(&Value::Bool(true)) {
                    seen.insert("DataTable.states".into());
                }
                if node.props.get("has_select") == Some(&Value::Bool(true)) && node.callbacks.contains_key("pick") {
                    seen.insert("DataTable.select".into());
                }
                if count("query_revision") > 0 && count("rows") < count("row_count") {
                    seen.insert("DataTable.query".into());
                }
            }
            _ => {}
        }
        // View callbacks have already run. Count the materialized rows,
        // headings, side cells and data cells that they produced.
        for child in &node.children {
            match node.kind.as_str() {
                "Rows" if child.props.contains_key("row") && !child.children.is_empty() => {
                    seen.insert("Rows.row".into());
                }
                "DataTable" if child.props.contains_key("column") && !child.children.is_empty() => {
                    seen.insert("DataTable.headings".into());
                }
                "DataTable" if child.props.contains_key("row") && child.children.iter().any(|c| c.props.contains_key("column") && !c.children.is_empty()) => {
                    seen.insert("DataTable.records".into());
                    for label in child.children.iter().flat_map(|cell| &cell.children) {
                        if let Some(state) = label.props.get("state").and_then(Value::as_str) {
                            seen.insert(option(element, "ItemState", state));
                        }
                    }
                }
                "Table" if child.props.contains_key("column") && !child.children.is_empty() => {
                    seen.insert("Table.heading".into());
                }
                "Table" if child.props.contains_key("row") => {
                    for cell in &child.children {
                        if cell.props.contains_key("column") && !cell.children.is_empty() {
                            seen.insert("Table.cell".into());
                        } else if cell.kind == "Text" {
                            seen.insert("Table.side".into());
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

const SUBJECTS: &str = r#"app Subjects {
    state quantity = 1
    state channel = 2
    view {
        Panel {
            Choices(["Length", "Mass", "Temperature"], quantity, subjects: [.length, .mass, .temperature], name: "Measurement", change: i => quantity = i)
            Choices(["Voice", "Music", "Film", "Effects"], channel, subjects: [.voice, .music, .film, .effects], name: "Channel", change: i => channel = i)
            Split {
                ItemList(name: "Subjects") {
                    ListItem(subject: .invoice, state: .warning) { Text("Invoice overdue") }
                    ListItem(subject: .notes, state: .normal) { Text("Notes") }
                    ListItem(subject: .file, state: .error) { Text("File missing") }
                    ListItem(subject: .folder) { Text("Folder") }
                    ListItem(subject: .mail) { Text("Mail") }
                    ListItem(subject: .project) { Text("Project") }
                    ListItem(subject: .availability) { Text("Availability") }
                    ListItem(subject: .departure) { Text("Departures") }
                    ListItem(subject: .study, state: .complete) { Text("Deck reviewed") }
                    ListItem(subject: .counter) { Text("Count") }
                    ListItem(subject: .sound) { Text("Sound") }
                }
                EmptyState(subject: .photo) { Text("No photos", style: .title, name: "Photo title") }
            }
        }
    }
}"#;

const ARCADE: &str = r#"app Arcade {
    state score = "10"
    view for line arcade.play {
        Commands("Game") { Button("Reset", press: () => score = "0") }
        Panel {
            Readout(previous: "High score", problem: "", localize_problem: true) {
                Field(score, change: s => score = s, name: "Points")
            }
            Playfield(world_width: 100, world_height: 80, camera: 5, landscape: false, framed: false, name: "World") {
                Sprite(image: "coin", x: 18, y: 19, w: 7, h: 8, frame: 2, flipped: true, name: "Coin",
                    pixels: [".0.", "010", ".0."], palette: [#887722,#ffcc66])
            }
        }
    }
}"#;

const COMPONENTS: &str = r#"app Components {
    state label="Native slots"
    state ink = #ffcc66
    view for line components.slots {
        Panel {
            Text(label, name: "Heading")
            ColorPicker(ink, name: "Ink", change: color => ink = color)
            ThemeTool("load", data: "current", name: "Load", change: s => label=s)
            ActivityBrowser("Overview", ["Overview", "CPU"], change: s => label=s)
            RemoteDisplay("1280x800", true, change: s => label=s)
            VectorCanvas("select", change: s => label=s)
            WaveEditor("linear", change: s => label=s)
            SheetEditor("values", change: s => label=s)
            ComparisonView("files", change: s => label=s)
            DatabaseBrowser("browse", change: s => label=s)
            FontBrowser("specimen", change: s => label=s)
            PaintCanvas("brush/5", change: s => label=s)
            VaultModel(id: "private") {
                VaultNavigation(pages: ["history", "entries"])
                VaultTools { VaultAction("new"); VaultAction("passwords"); VaultAction("history") }
                VaultSearch()
                VaultEntries(source: true)
                VaultStatus()
                PasswordPicker(account: true)
            }
            TerminalTool("devices")
            TerminalTool("quick-apply", data: to_text(label), name: "Apply")
            TerminalLayout(navigation: "sessions", setup: "welcome", resume: "welcome", session_color: "", change: s => label=s) {
                RexVault(preview: true) {
                    VaultLink(position: "top")
                    VaultNavigation(pages: ["entries", "access", "hosts", "history"])
                    VaultSearch()
                    VaultTools {
                        VaultAction("share"); VaultAction("access"); VaultAction("revoke")
                        VaultAction("hosts"); VaultAction("history")
                    }
                    VaultEntries()
                    VaultStatus()
                    VaultScope(all_hosts: true)
                    VaultLifetime([15, 60], always: true, custom: true)
                }
                Navigator(mode: "sessions") {
                    NavigationItem("Sessions", key: "sessions", icon: "terminal") { HostTree(preview_rows: 2); NavigationAction("Add Host…", command: "app.add_host") }
                    NavigationItem("Activity", key: "activity", icon: "pulse") { ActivityList(preview_rows: 4, minimap: true) }
                }
                PaneContent("setup") { Panel() { Text("Setup") } }
                ReportBook() {
                    ReportPage("Versions") {
                        ReportValue("Selected API", source: "api")
                    }
                }
                WorkspaceArea() {
                    TabStrip(new_tab: true, child_tabs: true, icons: true, orientation: "preference")
                    Breadcrumbs()
                    FindBar()
                    PaneGrid(actions: ["pane.close"], empty: "session.new", cursor_thickness: 1.5, cursor_rounded: true, cursor_glide: false,
                        corner: "bottom_right", taskbar: ["restore_all", "top_left", "bottom_right"])
                }
                StatusLine() { StatusItem("grid", detail: true, name: "Grid") }
                AppMenu("Edit", id: "edit") { CommandItem("Copy", command: "terminal.copy"); Line(); CommandList("files") }
                KeyBindings() { KeyBinding("client.tab.next", keys: "ctrl+tab", mode: "", profile: "next-tab", args: "", platform: "mac") }
                CommandBrowser(title: "Commands", palette: "Command Palette", hint: "Find", command: "Action", shortcut: "Key", source: "Source", arguments: "Arguments", empty: "None") {
                    CommandCategory("Everything", filter: "all")
                    CommandPage("Views", id: "command-views", groups: ["View"], keywords: ["sidebar"], hint: "Find a view", empty: "No views", query: "find") {
                        CommandItem("Show Sidebar", command: "app.toggle_sidebar")
                    }
                    CommandTool("Save", action: "save")
                }
                PreferenceBook(title: "Preferences", search: "all") {
                    PreferenceSection("Appearance", category: "Terminal", id: "appearance") {
                        PreferenceItem("client.setting.terminal.typography.size", label: "Font", editor: "slider", keywords: "zoom", detail: "Size in points")
                    }
                }
            }
            VolumePicker(action: "", change: s => label=s)
            UsageMap(action: "", collector: true, change: s => label=s)
            FolderView(mode: "list", navigator: true, change: s => label=s)
            CapturePreview(window: false, border: false, pointer: true, delay: 1, filename: "example", format: 1, change:s => label=s)
            CaptureDestination()
            CaptureActions()
        }
    }
}"#;

#[test]
fn relaxed_keypads_keep_the_requested_columns_when_there_is_extra_height() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Keys {
        view for line keys.pad {
            Panel(density:.relaxed) {
                Keypad(columns:1) {
                    Button("First")
                    Button("Second")
                }
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let nodes = room(w, 640, 480, scale);
        let a = named(&nodes, "First");
        let b = named(&nodes, "Second");
        near(a.x, b.x, "key left");
        near(a.height, b.height, "key height");
        assert!(b.y > a.y + a.height);
        inside(b, 640, 480);
    }
    w.close();
}

#[test]
fn a_window_draws_the_innermost_control_at_the_view_depth_limit() {
    let _lint = Lint::new();
    // The panel and the text take two of the VM's 64 levels. Use a
    // separate view per section to keep the source blocks shallow.
    let mut body = r#"Text("Dock 7", name: "Destination")"#.to_owned();
    let mut sections = String::new();
    for level in 0..62 {
        sections.push_str(&format!("view part{level}() {{ Section {{ {body} }} }}\n"));
        body = format!("part{level}()");
    }
    let hub = open_source(&format!("app Orders {{ view {{ Panel {{ {body} }} }} }}\n{sections}"));
    let window = &hub.windows[&1];
    let nodes = room(window, 840, 560, 1.);
    inside(named(&nodes, "Destination"), 840, 560);
    window.close();
}

#[test]
fn the_native_gallery_exercises_every_registered_control_argument_and_choice() {
    let _lint = Lint::new();
    let _restore = RestoreLook(theme::palette().mode);
    let mut seen = BTreeSet::new();
    let leading = PANES.replace(".even", ".leading");
    let trailing = PANES.replace(".even", ".trailing");
    let compact = DENSITY.replace(".regular", ".compact");
    let relaxed = DENSITY.replace(".regular", ".relaxed");
    let small_dashboard = MANIFEST.replace(".regular", ".compact");
    let large_dashboard = MANIFEST.replace(".regular", ".relaxed");
    let document = itinerary();
    let calendar = olo_kit::tr!("Calendar for {}", "Done on");
    for (source, anchor) in [
        (FORM, "Save draft"),
        (BAR, "Save shipment"),
        (RESERVATION, "Date input"),
        (TRIPS, "Dock"),
        (document.as_str(), "Dock"),
        (FOLDERS, "Message"),
        (PANES, "Filter"),
        (LEDGER, "Hours A"),
        (DAY, "Booked"),
        (date_picker::LOG, calendar.as_str()),
        (color_plane::CHANNELS, "Wheel"),
        (READINGS, "Spanish phrases"),
        (SUBJECTS, "Photo title"),
        (FIELDS, "Heading"),
        (EMPTY, "Guidance"),
        (CARGO, "Shipments"),
        (DOWNLOAD, "Transfer"),
        (UTILITIES, "Keys"),
        (breakdown::SCORES, "Scores"),
        (toggle_matrix::PATTERN, "Knock, Step 2"),
        (PORTIONS, "Portions"),
        (ARCADE, "Coin"),
        (COMPONENTS, "Heading"),
        (models::SERVICES, "Native controls"),
        (MANIFEST, "Totals"),
        (small_dashboard.as_str(), "Totals"),
        (large_dashboard.as_str(), "Totals"),
        (LIST, "Tickets"),
        (TABLE, "Schedule"),
        (WIDGETS, "Reference"),
        (HINTS, "Card"),
        (CUSTOM, "Continue"),
        (leading.as_str(), "Filter"),
        (trailing.as_str(), "Filter"),
        (DENSITY, "Use pickup point"),
        (compact.as_str(), "Use pickup point"),
        (relaxed.as_str(), "Use pickup point"),
    ] {
        let hub = open_source(source);
        let w = &hub.windows[&1];
        for look in [ThemeMode::Light, ThemeMode::Dark] {
            theme::set_standalone_mode(look);
            for scale in SCALES {
                let nodes = room(w, 840, 560, scale);
                inside(named(&nodes, anchor), 840, 560);
                let view = on(w, |w, _| w.picture.as_ref().unwrap().view.clone());
                observe(&mut seen, &view);
            }
        }
        w.close();
    }
    models::documents(&mut seen);
    let gaps = expected().difference(&seen).cloned().collect::<Vec<_>>();
    assert!(gaps.is_empty(), "Add native gallery examples for {}", gaps.join(", "));
}

#[test]
fn a_short_panel_leaves_the_spare_height_for_its_sibling() {
    let _lint = Lint::new();
    for stack in ["Column { BODY }", "BODY"] {
        let body = r#"Panel(density: .compact) {
            Text("Where do you want to start?")
            Toolbar { Button("Next", id: "next", press: () => visits += 1) }
        }
        Rows(1, name: "Jobs", height: 36, row: i => Text("Dock 7", name: "Destination"))"#;
        let hub = open_source(&format!("app Jobs {{ state visits = 0\n view {{ {} }} }}", stack.replace("BODY", body)));
        let w = &hub.windows[&1];
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            let mut top = None;
            for height in [320, 700] {
                let nodes = room(w, 540, height, scale);
                let list = part(&nodes, "List", "Jobs");
                let next = part(&nodes, "Button", "Next");
                separate(next, list);
                assert!(list.y - (next.y + next.height) <= 2. * m::BOX_INSET, "{stack} {next:?} {list:?}");
                near(list.y + list.height, height as f32, "bottom of the list");
                near(list.y, *top.get_or_insert(list.y), stack);
                encloses(list, named(&nodes, "Destination"));
            }
        }
        w.close();
    }
}

#[test]
fn virtual_rows_use_the_available_space_in_a_plain_stack() {
    let _lint = Lint::new();
    let source = r#"app Jobs {
        view jobs() { Rows(1, name: "Jobs", height: 36, row: i => Text("Dock 7", name: "Destination")) }
        view { Panel {
            STACK
            Text("One stop", name: "Summary")
        } }
    }"#;
    for (stack, fixed) in [("Row { jobs() }", None), ("Row { Section { jobs() } }", None), ("Column { Section { jobs() } }", None), ("Row { Section(width: 180) { jobs() } }", Some(180.))] {
        let hub = open_source(&source.replace("STACK", stack));
        let w = &hub.windows[&1];
        for width in [330, 840] {
            let nodes = room(w, width, 320, 1.);
            let list = part(&nodes, "List", "Jobs");
            let summary = named(&nodes, "Summary");
            near(list.width, fixed.unwrap_or(summary.width), stack);
            assert!(list.height >= 36., "{stack} {list:?}");
            encloses(list, named(&nodes, "Destination"));
            separate(list, summary);
        }
        w.close();
    }
}

#[test]
fn virtual_rows_use_their_height_for_each_row_and_fill_the_pane() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Visits {
        view {
            Workspace(balance: .even) {
                Pane(.list) {
                    ItemList(name: "Jobs") { ListItem { Text("Filter") } }
                }
                Pane(.detail, name: "Detail") {
                    Rows(1000, height: 24, name: "History", row: i => Text("Visit {i}", name: "Entry {i}"))
                }
                ActionBar { Button("Done", press: () => {}) }
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for (width, height) in [(840, 560), (360, 432), (330, 207)] {
            let nodes = room(w, width, height, scale);
            inspect(&nodes, &["History", "Done"], width, height);
            let history = named(&nodes, "History");
            near(history.height, named(&nodes, "Detail").height, "history pane height");
            near(named(&nodes, "Entry 1").y - named(&nodes, "Entry 0").y, 24., "row height");
            if height == 207 {
                absent(&nodes, &["Jobs"]);
            } else {
                let jobs = named(&nodes, "Jobs");
                separate(jobs, history);
                near(jobs.height, history.height, "equal pane heights");
            }
        }
    }
    w.close();
}

#[test]
fn list_items_leave_control_enter_to_the_window() {
    let _lint = Lint::new();
    let source = r#"app Jobs {
        state opened = 0
        state logged = 0
        on key(k) {
            if k.ctrl && k.name == "Enter" { logged += 1 }
        }
        view job(i: Int) {
            ListItem(id: "job-{i}", name: "Job {i}", press: () => opened += 1) {
                Text("Job {i}")
            }
        }
        view {
            Panel {
                INSERT_LIST
                Text("{opened}/{logged}", name: "Events")
            }
        }
    }"#;
    for list in ["ItemList { job(0) }", "Rows(100, height: 26, row: i => job(i))"] {
        let hub = open_source(&source.replace("INSERT_LIST", list));
        let w = &hub.windows[&1];
        type_key(w, "tab");
        type_key(w, "enter");
        assert_eq!(read(w, "Events"), "1/0", "{list}");
        type_key(w, "ctrl-enter");
        assert_eq!(read(w, "Events"), "1/1", "{list}");
        type_key(w, "space");
        assert_eq!(read(w, "Events"), "2/1", "{list}");
        for key in ["enter", "space"] {
            on(w, move |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse(key).unwrap(), is_held: true })).recv_timeout(Duration::from_secs(5)).unwrap();
            wait(w);
            assert_eq!(read(w, "Events"), "2/1", "{list}");
        }
        w.close();
    }
}

#[test]
fn a_list_caption_shares_the_baseline_of_its_name_and_value() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Visits {
            view {
                ItemList {
                    ListItem {
                        Text("Wetlands")
                        Text("Sample", style: .caption)
                        Text("24 Dec 2026", digits: true)
                    }
                    ListItem {
                        Text("Hill", style: .body)
                        Text("Draft", style: .caption)
                        Text("25 Dec 2026", style: .body, digits: true)
                    }
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [840, 330] {
            room(w, width, 320, scale);
            let lines = lint::drawn(w, review::drawn_lines);
            for name in ["Wetlands", "24 Dec 2026"] {
                assert!((baseline(&lines, "Sample") - baseline(&lines, name)).abs() < 0.51, "{scale}× at {width}: {lines:?}");
            }
            for name in ["Hill", "25 Dec 2026"] {
                assert!((baseline(&lines, "Draft") - baseline(&lines, name)).abs() < 0.51, "{scale}× at {width}: {lines:?}");
            }
        }
    }
    w.close();
}

#[test]
fn scrolling_forms_leave_room_between_their_values_and_the_bar() {
    let _lint = Lint::new();
    let list = r#"app Channels {
        state gain = 80.0
        view {
            Panel(density: .compact) {
                ItemList {
                    Form {
                        for i in [1, 2, 3, 4, 5, 6] {
                            Toolbar {
                                Slider(gain, name: "Voice {i}", from: 0.0, to: 100.0, step: 1.0, change: n => gain = n)
                                Text("80%", name: "Level {i}", digits: true)
                            }
                        }
                    }
                }
            }
        }
    }"#;
    let split = list.replace("ItemList {", r#"Split { Preview("", name: "Preview")"#);
    let headed = list.replace("ItemList {", r#"ListItem { Text("Source", style: .heading); Text("Gain", name: "Gain heading", style: .heading) }; ItemList {"#);
    let mixed = headed.replace(
        "ItemList {",
        r#"ItemList {
        ListItem { Text("Speakers"); Stepper(1, name: "Count", from: 1, to: 9) }
    "#,
    );
    for source in [list, split.as_str(), headed.as_str(), mixed.as_str()] {
        let hub = open_source(source);
        let w = &hub.windows[&1];
        for scale in SCALES {
            for (height, scrolls) in [(560, false), (207, true), (560, false)] {
                let nodes = room(w, 840, height, scale);
                let bar = nodes.iter().find(|n| n.role == "ScrollBar" && !n.offscreen);
                assert_eq!(bar.is_some(), scrolls, "{height} at {scale}×");
                let edge = bar.map_or(840. - m::WINDOW_INSET, |b| b.x - m::TIGHT);
                near(right(named(&nodes, "Voice 1")), edge, "slider end");
                near(right(named(&nodes, "Level 1")), edge, "reading end");
                if source == headed || source == mixed {
                    let heading = right(named(&nodes, "Gain heading"));
                    near(heading, right(named(&nodes, "Level 1")), "heading and value cells");
                    // The right-aligned ink rounds inward to a device pixel.
                    let ink = lint::drawn(w, review::drawn_text);
                    let title = ink.iter().find(|t| t.label == "Gain").unwrap();
                    let gap = (heading - title.rect.right()) * scale;
                    assert!((-0.02..=1.02).contains(&gap), "{gap} pixels between the heading and its right edge at {scale}×");
                }
            }
        }
        w.close();
    }
}

#[test]
fn a_scrolling_form_keeps_a_whole_reading_and_the_full_scroll_track() {
    let _lint = Lint::new();
    // The first channel can fill a short pane on its own. Hide the rest
    // to check that a previous cut leaves no bar on the smaller form.
    let source = MIXER
        .replace("Toolbar(subject: .music)", "Toolbar(subject: .music, away:current.muted)")
        .replace("Toolbar(subject: .effects)", "Toolbar(subject: .effects, away:current.muted)")
        .replace("ListItem()", "ListItem(away:current.muted)");
    let hub = open_source(&source);
    let w = &hub.windows[&1];
    for scale in SCALES {
        for (width, height) in [(330, 207), (408, 204), (840, 560)] {
            let nodes = room(w, width, height, scale);
            let channels = named(&nodes, "Channels");
            let voice = named(&nodes, "Voice");
            let bar = nodes.iter().find(|n| n.role == "ScrollBar" && !n.offscreen);
            assert!(bottom(voice) <= bottom(channels));
            if height == 560 {
                assert!(bar.is_none());
                named(&nodes, "Music level");
                named(&nodes, "Effects");
                continue;
            }
            let track = bar.expect("a short form needs a vertical bar");
            near(track.y - channels.y, SCROLL_BAR, "space above the track");
            near(bottom(channels) - bottom(track), SCROLL_BAR, "space below the track");
            let next = nodes.iter().find(|n| n.name.as_deref() == Some("Music level")).unwrap();
            assert!(next.offscreen, "{width}×{height} at {scale}× exposed {} points of the next reading", next.height);
            click_button(w, "Mute");
            let reduced = room(w, width, height, scale);
            assert!(!reduced.iter().any(|n| n.role == "ScrollBar" && !n.offscreen));
            click_button(w, "Mute");
        }
    }
    w.close();
}
