use super::*;
use olo_kit::MouseButton::Left;

pub(super) const CHANNELS: &str = r##"app Paint {
    state part = 0
    state hue = 120
    state ink = #00ff0080
    view {
        Panel(density: .compact, pad: if window.short || window.narrow { 12 } else { 16 }) {
            Row(gap: 6, align: .center) {
                ColorPicker(ink, name: "Wheel", id: "wheel", plane: true, change: shade => ink = shade)
                Column(gap: 6, align: .start) {
                    Choices(["Hue", "Saturation", "Lightness"], part, presentation: .menu, name: "Channel", change: i => part = i)
                    Stepper(hue, from: 0, to: 359, name: "Degrees", change: i => hue = i)
                }
                Toolbar(grow: 1, density: .compact) {
                    Slider(hue, from: 0, to: 359, step: 1, name: "Adjust channel", change: i => hue = round(i))
                    Text("#caeacf", mono: true, name: "Sample")
                }
            }
            ActionBar(density: .compact) { Button("Close", press: () => hue = 0) }
        }
    }
}"##;

#[test]
fn translated_rgb_fields_fit_both_the_panel_and_a_narrower_picker() {
    crate::catalog::test_language::in_language("pt-BR", || {
        let _lint = Lint::new();
        let hub = open_source(
            r#"app Colors {
            state ink = #ffb480
            view {
                Panel(pad: 16) {
                    ColorPicker(ink, id: "full", name: "Full", change: next => ink = next)
                    ColorPicker(ink, id: "narrow", name: "Narrow", width: 160, change: next => ink = next)
                }
            }
        }"#,
        );
        let window = &hub.windows[&1];
        for scale in SCALES {
            let nodes = room(window, 320, 320, scale);
            let mut fields: Vec<_> = nodes.iter().filter(|n| n.role == "TextInput" && !n.offscreen).collect();
            fields.sort_by(|a, b| a.y.total_cmp(&b.y));
            assert_eq!(fields.len(), 6);
            for (picker, width) in fields.chunks_exact(3).zip([288., 160.]) {
                for field in picker {
                    near(field.x, picker[0].x, "RGB field alignment");
                    near(right(field), 16. + width - m::TEXT_INSET, "RGB values at the edge of the picker");
                    assert!(field.width >= 24., "{field:?} at {scale}×");
                }
            }
        }
        window.close();
    });
}

#[test]
fn the_color_plane_has_room_beside_two_aligned_channel_rows() {
    let _lint = Lint::new();
    for source in [CHANNELS.to_owned(), CHANNELS.replace("Adjust channel", "Kanal anpassen").replace("Hue", "Farbton").replace("Saturation", "Sättigung").replace("Lightness", "Helligkeit")] {
        let (title, caption) = if source.contains("Farbton") { ("Farbton", "Kanal anpassen") } else { ("Hue", "Adjust channel") };
        let hub = open_source(&source);
        let w = &hub.windows[&1];
        for scale in SCALES {
            for (width, height) in [(640, 400), (346, 220), (346, 480), (720, 480), (560, 220)] {
                let nodes = room(w, width, height, scale);
                inspect(&nodes, &["Wheel", "Channel", "Degrees", caption, "Sample", "Close"], width, height);
                let wheel = named(&nodes, "Wheel");
                let pick = named(&nodes, "Channel");
                let input = named(&nodes, "Degrees");
                let slider = named(&nodes, caption);
                assert_eq!(wheel.role, "ColorPicker");
                assert_eq!(wheel.value.as_deref(), Some("#00ff0080"));
                assert!(wheel.clickable && wheel.enabled);
                near(wheel.width, wheel.height, "wheel shape");
                near(wheel.width, if height == 220 || width == 346 { 48. } else { 84. }, "wheel size");
                assert!(right(wheel) + m::TIGHT - 1. <= pick.x);
                let plus = nodes.iter().filter(|n| !n.offscreen && n.role == "Button" && (n.y - input.y).abs() <= 1.).map(right).fold(0., f32::max);
                assert!(plus > right(input) && plus + m::TIGHT - 1. <= slider.x, "The channel buttons need room beside the slider.");
                let middle = |n: &UiNode| n.y + n.height / 2.;
                near(middle(wheel), (middle(pick) + middle(input)) / 2., "wheel and controls");
                near(middle(input), middle(slider), "number and slider");
                let lines = lint::drawn(w, review::drawn_lines);
                near(baseline(&lines, title), baseline(&lines, caption), "channel and meter heading");
                near(baseline(&lines, caption), baseline(&lines, "#caeacf"), "heading and sample");
            }
        }
        w.close();
    }
}

const PICKER: &str = r#"app Inks {
    state ink = #00ffff80
    state edits = 0
    state locked = false
    view {
        Panel {
            ColorPicker(ink, name: "Wheel", id: "wheel", plane: true, disabled: locked,
                change: shade => { ink = shade; edits += 1 })
            Text(ink.hex, name: "Chosen")
            Text("{edits}", name: "Changes")
            Button("Next", id: "next", press: () => edits += 1)
        }
        Commands("Edit") { Button("Lock", id: "lock", press: () => locked = true) }
    }
}"#;

#[test]
fn dragging_the_wheel_previews_locally_and_commits_once_at_the_rim() {
    let _lint = Lint::new();
    let hub = open_source(PICKER);
    let w = &hub.windows[&1];
    let nodes = room(w, 400, 300, 1.);
    let wheel = named(&nodes, "Wheel");
    let at = center(w, "Wheel");
    let out = olo_kit::point(at.x + px(wheel.width * 2.), at.y);
    click_at(w, at, Left, true);
    assert!(on(w, |w, _| w.controls.selecting()));
    on(w, move |_, cx| cx.headless_move(out, Some(Left), Default::default())).recv_timeout(Duration::from_secs(5)).unwrap();
    wait(w);
    assert_eq!(read(w, "Wheel"), "#ff000080");
    assert_eq!(read(w, "Chosen"), "#00ffff80");
    assert_eq!(read(w, "Changes"), "0");
    click_at(w, out, Left, false);
    wait(w);
    assert_eq!(read(w, "Chosen"), "#ff000080");
    assert_eq!(read(w, "Changes"), "1");
    click_at(w, at, Left, true);
    type_key(w, "escape");
    assert!(!on(w, |w, _| w.controls.selecting()));
    click_at(w, at, Left, false);
    wait(w);
    assert_eq!(read(w, "Changes"), "1");
    click_at(w, at, Left, true);
    type_key(w, "tab");
    assert!(!on(w, |w, _| w.controls.selecting()));
    click_at(w, at, Left, false);
    wait(w);
    assert_eq!(read(w, "Changes"), "1");
    click_at(w, at, Left, true);
    on(w, |v, cx| v.window_activated(false, cx));
    assert!(!on(w, |w, _| w.controls.selecting()));
    click_at(w, at, Left, false);
    wait(w);
    assert_eq!(read(w, "Changes"), "1");
    w.close();
}

#[test]
fn keyboard_color_edits_leave_tab_shortcuts_and_disabled_pickers_alone() {
    let _lint = Lint::new();
    let hub = open_source(PICKER);
    let w = &hub.windows[&1];
    type_key(w, "tab");
    assert!(named(&lint::nodes(w), "Wheel").focused);
    type_key(w, "home");
    assert_eq!(read(w, "Chosen"), "#80808080");
    type_key(w, "end");
    assert_eq!(read(w, "Chosen"), "#00ffff80");
    type_key(w, "right");
    assert_ne!(read(w, "Chosen"), "#00ffff80");
    type_key(w, "left");
    assert_eq!(read(w, "Chosen"), "#00ffff80");
    type_key(w, "ctrl-right");
    assert_eq!(read(w, "Changes"), "4");
    type_key(w, "tab");
    assert!(named(&lint::nodes(w), "Next").focused);
    let at = center(w, "Wheel");
    click_at(w, at, Left, true);
    press(w, "otalk:lock");
    wait(w);
    click_at(w, at, Left, false);
    wait(w);
    let nodes = lint::nodes(w);
    let locked = named(&nodes, "Wheel");
    assert!(!locked.enabled && !locked.clickable);
    assert_eq!(read(w, "Chosen"), "#00ffff80");
    assert_eq!(read(w, "Changes"), "4");
    assert!(!on(w, |w, _| w.controls.selecting()));
    w.close();
}
